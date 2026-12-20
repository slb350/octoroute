# Octoroute - Tiered Local/Cloud Inference Fabric

October 16 CI placement: Steve selected homelab-1 for all existing ai-1 self-hosted Linux CI roles
and their mutation offloads. The homelab repository's `docs/37-homelab-1-ci-return.md` owns cutover
status and recovery. The transport's historical `AI1_*` names and
`mutants-ai1-transport.sh` filename remain compatibility interfaces.

This AGENTS.md is the tracked, authoritative instruction file for agents working in this repository. A local `CLAUDE.md` stays gitignored; it imports this file with `@AGENTS.md` and may add private notes.
Keep AGENTS.md in the published Cargo package. The source-layout, response-header,
and metric-inventory tests read it from the crate root.

## Project overview

Octoroute v4 is a Rust/Axum session-, capacity-, and quota-aware inference
fabric that fronts local homelab pools (llama.cpp, Strata, oMLX, generic
OpenAI-compatible), cloud/subscription HTTP providers (OpenAI Chat Completions,
OpenAI Responses, Anthropic Messages), one-shot Codex CLI workers, and
`external_managed` native CLI lanes (`pi` Codex, Claude Code) behind one
authenticated gateway and embedded SQLite WAL state store.

```text
Client / Orchestrator -> Octoroute v4 (scoped auth, SQLite WAL state, live reload)
                      -> Data plane: /v1/chat/completions, /v1/messages, /v1/responses
                      -> Control plane: /v1/leases*, /v1/budget, /v1/usage, /v1/providers/*/quota|override|cooldown, /v1/admin/reload
                      -> Local pool member (llama.cpp / Strata / oMLX + shared resource_groups + connect-time IP guard)
                      -> HTTP provider (OpenAI / OpenAI Responses / Anthropic native or translated)
                      -> Codex CLI provider (one-shot ChatGPT subscription)
                      -> external_managed provider (lane/quota/usage control plane for native CLIs)
```

Routing is configuration plus live capacity/quota state. Octoroute never
classifies a prompt to choose a destination; callers name a virtual route and
Octoroute resolves ordered tiers (`[[routing.routes.tiers]]`) while enforcing
strict session pinning, quota hysteresis, reactive 429 cooldowns, and lane caps.

## Runtime contract

- Rust edition 2024; MSRV 1.90.0. Development is pinned to 1.97.1 by
  `rust-toolchain.toml`; CI is authoritative for MSRV.
- `Cargo.lock` is tracked because Octoroute ships a deployable binary.
- Data plane endpoints: `POST /v1/chat/completions`, `POST /v1/messages`
  (native Anthropic passthrough; accepts `Authorization: Bearer` or `x-api-key`,
  routes to `protocol = "anthropic"` providers or local pools with `"messages"`
  capability, and forwards validated `anthropic-beta` headers),
  `POST /v1/responses` (native OpenAI Responses passthrough), and `GET /v1/models`
  (filtered by the authenticated client's `allowed_routes`).
- Control plane endpoints (`orchestrator`+ role): `POST/GET /v1/leases`
  (optional `protocol` and `mode`), `GET/DELETE /v1/leases/{id}`,
  `POST /v1/leases/{id}/heartbeat`, `GET /v1/budget`, `GET /v1/usage`
  (filters include `client`, `route`, `job_id`, `lease_id`, `target`, `since`,
  and `until`, reporting `error_requests`), `PUT /v1/providers/{name}/quota`.
- Admin endpoints (`admin` role): `PUT/DELETE /v1/providers/{name}/override`,
  `DELETE /v1/providers/{name}/cooldown`, `POST /v1/admin/reload` (in addition
  to `SIGHUP`), `GET /metrics`.
- `GET /health/live` is process liveness (`config_version: 4`).
- `GET /health/ready` and `/health` return aggregate readiness (`ready`,
  `degraded` when a target is unhealthy or a configured quota window is stale,
  or `not_ready`). The per-pool and per-provider breakdown is returned only to
  an `orchestrator`+ caller, and the snapshot is cached for 5 seconds.
- Health endpoints are intentionally unauthenticated.

## Model intent

A client `model` is a **route name**, never a provider slug. Identifiers are
1-128 characters of ASCII letters, digits, dots, underscores, and hyphens, so a
v2-style `provider/model` passthrough returns 400. The route resolves the
provider.

| Client model | Destination |
| --- | --- |
| `auto` | Alias for `routing.default_model` |
| `auto-route` | Local pools first, then providers |
| `worker` | Local worker pool only |
| `supervisor` | Optional local supervisor, then providers |
| `local` | Local pools only |
| `cloud-sota` | Provider-only escalation |

`X-Octoroute-Privacy: local-only` narrows a route to its local steps before
admission. A route declaring `privacy = "local_only"` is narrowed the same way
whether or not the header is present, so the guarantee does not depend on
configuration validation having refused provider steps. Combining the header
with a `cloud_only` route is an error.

## Routing policy

For each step in the plan, in order:

1. authenticate before reading the request body;
2. validate bounded JSON and explicit route/privacy intent;
3. for a local pool: reject a request whose output reservation plus safety
   tokens already exceed the context window before probing anything, then
   acquire a member permit, check cached health and a free `/slots` entry,
   obtain exact input tokens from `/v1/chat/completions/input_tokens`, and
   verify input + output + safety reserve fits the context window;
4. for a provider: acquire a permit, resolve the cached credential, and build
   the protocol-specific request;
5. on rejection, fall forward only when the route's `fallback_on` set contains
   the resulting trigger.

The output reservation reads `n_predict` first, then `max_completion_tokens`,
then `max_tokens`. llama.cpp's `oaicompat_chat_params_parse` overwrites the
`max_tokens`-derived value with an explicit `n_predict`, so any other precedence
budgets one number while the member attempts another.

The permit is acquired before the probes so two of Octoroute's own requests
cannot both claim the same free `/slots` entry. The cost is a false `busy` for a
second request arriving while the first holds the permit through its probes.

A 4xx from the token-count endpoint is a **request** rejection, not member
incapability: the endpoint applies the chat template, so the failure is
deterministic across members and must not be retried against them. Only 404 and
501, an unparseable body, and statuses describing the member rather than the
request report `TokenCountUnavailable`.

Fallback triggers are a closed set: `busy`, `unhealthy`, `context_overflow`,
`incompatible`, `rate_limited`, `precommit_failure`, `budget_exhausted`,
`unauthenticated`.
`unauthenticated` is **outside** the default set: an expired or missing
credential must surface rather than silently reroute traffic and spend. It is
honoured symmetrically at credential resolution and at a dispatch-time 401,
403, or 407;
an upstream 401 is never returned in a form a client reads as its own
credential failing.

Session pinning defaults to `pin_policy = "strict"`: once a session is bound
(explicitly via `POST /v1/leases` or implicitly on Turn 1 via
`X-Octoroute-Session`), Turns 2..N never silently switch provider or model.
Existing pinned turns stay allowed between `admit_cap_pct` and `hard_cap_pct`
(hysteresis) and fail closed with `X-Octoroute-Reset-At` / `Retry-After` once
`hard_cap_pct` or a 429 cooldown is hit. Opt-in `pin_policy = "same_model_replica"`
allows failing over across healthy members of the same local pool; opt-in
`pin_policy = "allow_context_escalation"` allows one-way escalation on
`context_overflow` and rebinds the lease.

A terminal route error reports the rejection that governed the route, not the
state of the last step tried.

## Proxy invariants

- On local and OpenAI-compatible HTTP paths, preserve the bounded JSON object
  and unknown request fields. Replace the client route name with the destination
  model, enforce the server-owned policy (with optional `cost_tier`: `low` |
  `medium` | `high` | `max`, defaulting to `low`) whenever the OpenRouter Auto
  profile is configured - written under the plugin id the configured model
  reads (`auto-beta-router` for `openrouter/auto-beta`, `auto-router`
  otherwise) and with a client `cost_tier`, `models`, `allowed_models`, and
  `excluded_models` removed from `jev-router`/`decisions-router` entries that
  OpenRouter documents as overriding the routing policy - and send `User-Agent: octoroute/<version>` on pooled
  cloud HTTP requests.
- On `POST /v1/messages`, validate and deduplicate `anthropic-beta` (up to 16
  comma-separated bounded ASCII identifiers) and forward it upstream;
  malformed or oversized values fail closed with `400`.
- Target exclusion accepts `X-Octoroute-Exclude-Targets` (canonical) and
  `X-Octoroute-Exclude` (alias) with `pool:<name>`, `provider:<name>`, or bare
  `<provider>` values; `X-Octoroute-Exclude-Provider` is deprecated.
- When a provider configures `profile = "opencode_go"`, require a validated
  per-conversation session ID (from `X-Octoroute-Session`, or fallback
  `x-opencode-session` when `X-Octoroute-Session` is absent) before taking a
  permit or resolving credentials, fail closed as `incompatible` when no session
  ID is supplied, and forward that ID upstream in `x-opencode-session`.
- A configured HTTP provider default (`reasoning_effort`, `temperature`, or
  `max_tokens`) applies only when the adapter permits it and finds no
  corresponding caller control (on `POST /v1/responses`, mapping to
  `reasoning.effort`, `temperature`, and `max_output_tokens`). Apply a local
  pool's `default_reasoning_effort` only when the pool declares the `reasoning`
  capability and the caller supplied no non-null reasoning control, and supply
  `default_max_output_tokens` as `max_tokens` on local `/v1/messages` when
  omitted.
- `PoolLease` carries the live local HTTP client so atomic config reloads do not
  disrupt or mismatch in-flight local requests.
- Serialize an admitted local request once and reuse the same bytes for
  llama.cpp token counting and inference.
- Forward response status, body bytes, SSE comments/data, `[DONE]`, usage,
  errors, and the actual selected model without reconstruction.
- Buffer the first upstream body chunk as the response commit boundary.
- Never switch target after the first client-visible body byte.
- Hold local, provider, and inbound permits through the response body lifetime.
- Never forward inbound Authorization to an upstream.
- Never return upstream credentials or unsafe response headers to a client.
  Response headers are rebuilt from a fixed allowlist, so a new upstream header
  fails closed.
- Refuse upstream redirects. The Anthropic protocol sends the credential in a
  custom `x-api-key` header, which reqwest does not strip across origins; a 3xx
  is a pre-commit failure.
- Two pooled rustls clients separate local and cloud trust boundaries: the local
  client enforces a connect-time DNS/IP CIDR guard (loopback, RFC 1918,
  link-local, ULA, and opt-in `trusted_local_cidrs`) with optional
  `local_ca_cert_path`; the provider client serves HTTPS cloud upstreams.
  Credentials are applied per request.
- Passive token accounting taps non-streaming JSON and SSE streams in memory
  (recording counts into SQLite and Prometheus without ever logging prompts or
  completion text).

## Anthropic adapter contract

- Thinking is opt-in: the caller's reasoning control or the provider's
  `reasoning_effort`. A route default must never enable it.
- `max_tokens` covers thinking and the answer. The thinking budget claims at
  most half of it. An enabled budget below Anthropic's 1024-token minimum is
  `incompatible`.
- With thinking enabled, any non-null caller `temperature`, `top_p`, or
  `top_k`, or a configured provider `temperature`, makes the step
  `incompatible`.
- A `system` or `developer` turn after conversation content fails closed. It
  cannot be represented in place, and hoisting it would silently promote a
  mid-conversation instruction to a global one.
- `tool_choice: "none"` emits `{"type": "none"}` and keeps the tools array, so
  prior `tool_use`/`tool_result` history stays valid.
- Unknown content blocks, SSE events, and deltas are skipped behind a counter.
  `redacted_thinking` is the concrete case. `error` events stay fatal.
- Unrecognized `stop_reason` values pass through; `refusal` and `pause_turn` are
  not stops.
- Absent upstream usage omits the key rather than reporting zeros.
- Upstream error bodies preserve `error.message` and `error.type`.
- OpenAI fields with no verified mapping fail closed as `incompatible`, at
  every nesting level. The allowlist applies to message objects, content
  blocks, tool and function objects, and the `reasoning` object, not only to
  the top level: a dropped nested key hands the caller a plausible answer to
  a request it did not make. The adapter maps `reasoning.effort`,
  `reasoning.enabled`, and `reasoning.max_tokens` to thinking controls; the
  documented `none` effort level (OpenAI's `ReasoningEffort` enum and
  OpenRouter's reasoning guide list it, describing it as disabling reasoning
  entirely) maps to the same explicit thinking-off control as
  `reasoning.enabled: false`, including beating a provider-configured default;
  `none` with `reasoning.enabled: true` contradicts itself and fails closed,
  while `minimal` and `max` have no verified thinking-budget mapping and stay
  `incompatible`.
  It accepts `reasoning.exclude: false` and rejects `reasoning.exclude: true`
  as `incompatible`. Coding-harness ergonomics accepted explicitly:
  `stream_options` (`include_usage`), echoed assistant `reasoning_content`,
  empty string `""` `tool` results (while `null` and `[]` fail closed), and
  tool function `strict: false` (`strict: true` fails closed).
- `parallel_tool_calls: false` translates to `disable_parallel_tool_use: true`
  on Anthropic `tool_choice` (defaulting `tool_choice` to `{"type": "auto"}`
  when omitted, and failing closed as `incompatible` when `tools` is absent or
  `tool_choice` is `"none"`); `parallel_tool_calls: true` uses Anthropic's
  default; non-boolean values fail closed as `incompatible`.
- `response_format` accepts `{"type": "text"}` as a no-op and translates
  `{"type": "json_schema", "json_schema": {"name", "schema", ...}}` into
  Anthropic `output_config.format` when `strict` is omitted, `null`, or `true`;
  `strict: false` and missing or invalid schema metadata fail closed as
  `incompatible`.

## Codex CLI contract

- `env_clear()` plus an allowlist, argv vector with no shell,
  `--sandbox read-only`, `--ephemeral`, `--ignore-user-config`, `-a never`, six
  `--disable` flags, `project_doc_max_bytes=0`, `kill_on_drop`, bounded
  file-backed capture, and a timeout that kills the child.
- Unknown event and item types are skipped behind a counter, including events
  trailing `turn.completed`, so a future CLI adding one does not fail the
  run; `error` and `turn.failed` stay fatal and `turn.completed` is still
  required, so a truncated run is rejected.
- A CLI authenticated with an API key instead of the ChatGPT subscription is
  `unauthenticated`, never `unhealthy`. It is an operator error, and
  `unhealthy` is in the default fallback set, so the wrong mapping spills
  every request and its spend to the next step in silence.
- `turn.completed` usage becomes an OpenAI `usage` object.
- Responses are complete, not incremental: the CLI returns its answer as one
  final JSON agent message, so a streaming request receives one SSE chunk plus
  `[DONE]`. Octoroute does not claim token-by-token streaming.
- Cleanup of a process group that is already gone is not a failure. `ESRCH`
  says so on its own; `EPERM` does so only once our own leader has exited,
  because a leader we still own would have accepted the signal. Darwin reports
  a recycled pgid as `EPERM`. A leader still running that we may no longer
  signal is a real failure and must surface: `api_key_command` runs an
  operator's executable, and one that changes credentials leaves a process this
  guard cannot reap. Only `ProcessGroup::terminate` can settle `EPERM`; `Drop`
  has no child to ask.
- A failure inside cleanup never replaces the error that caused cleanup to run.
  `OutputTooLarge` and `Timeout` are what the route's fallback policy reads;
  reporting `Process` in their place changes the routing decision.
- `deploy/octoroute.service` deliberately omits `MemoryDenyWriteExecute` and
  `RestrictNamespaces`: both propagate to the Codex child, faulting any JIT and
  potentially blocking Codex's own read-only sandbox.

## Configuration and secrets

Configuration requires `config_version = 4`. Secret-bearing TOML fields contain
environment variable names, never values:

```dotenv
OCTOROUTE_API_KEY=<long random client credential>
OPENROUTER_API_KEY=<OpenRouter credential>
```

An optional ignored `.env` beside `config.toml` is read without mutating the
process environment. Process variables take precedence, except that an
exported-but-empty variable does not shadow a `.env` value. Inbound callers
authenticate against `[[server.clients]]` with static `*_env` keys, roles
(`inference`, `orchestrator`, `admin`), optional `allowed_routes`, optional
forced `privacy = "local_only"`, and optional per-client `requests_per_minute`.

- Provider endpoints must use HTTPS. URLs cannot contain embedded credentials,
  queries, or fragments.
- Local pool members must resolve strictly inside loopback, private-range,
  link-local, ULA, or explicitly configured `server.trusted_local_cidrs` (e.g.
  `100.64.0.0/10` for Tailscale). Hostnames are validated at connect time by
  `LocalDnsResolver` so DNS rebinding to a public IP fails closed before any
  bytes are sent.
- Local pools declare `probe_mode` (`llama_cpp`, `strata`, `omlx`, or
  `openai_compatible`), `context_admission` (`exact`, `estimate`, or `skip`),
  `capabilities` (requiring `chat` or `messages`, where `LocalCapability::Messages`
  enables native `POST /v1/messages` routing), optional `resource_group`
  references for shared homelab GPU/memory concurrency and loaded-model
  affinity, and per-member `max_active_sessions` (enforced atomically at both
  request admission and `POST /v1/leases`). `strategy` on local pools is an
  optional legacy no-op retained for v4 compatibility.
- Atomic live reload (`SIGHUP` or `POST /v1/admin/reload`) maintains reload
  continuity: `PoolLease` carries the live local HTTP client, `FabricMetrics`
  preserves monotonic counters and routing histogram counts/buckets,
  `ResourceGroupRegistry` preserves warm `loaded_model` state when
  `prefer_loaded_model = true`, and background retention sweeps prune inactive
  (released or expired) `leases` older than `server.usage_retention_days` in
  bounded batches alongside `usage_events`.
- HTTP providers require exactly one of `api_key_env` or `api_key_command`.
  Resolved credentials are cached for five minutes and discarded on 401, 403,
  or 407. Commands and `quota.command` pollers run under an allowlisted
  environment with process-group isolation.
- Optional `first_byte_timeout_ms` (pools and providers) bounds how long a hung
  upstream holds permits before the route falls forward. Set it only from
  measured behavior; unset, Octoroute invents no deadline.
- `token_count_timeout_ms` (pools) is the token-count deadline, separate from
  the two-second health/slot probe timeout.
- Configuration errors never interpolate raw configuration values.

`ProviderConfig::runtime` is a sum type (`Http { endpoint, protocol,
credential }`, `CodexCli { executable }`, or `ExternalManaged`). The validator
enforces that shape so no runtime code recovers a discriminant with `expect`.

## Source layout

```text
src/
  main.rs                     # startup, SIGHUP reload, telemetry, bounded graceful shutdown
  cli.rs                      # CLI, v4 config template, offline check, and operator control subcommands
  client.rs                   # thin HTTP client for CLI control-plane subcommands
  telemetry.rs
  lib.rs                      # library target the integration tests import
  gateway/
    auth.rs                   # scoped static client authentication (inference/orchestrator/admin)
    env.rs                    # process + optional dotenv, SecretString
    http_client.rs            # shared pooled rustls cloud client, no redirects
    request.rs                # schema-preserving request facts & capability inference (chat, messages, responses)
    fabric/
      anthropic/              # response, shared error, and:
        request.rs + request/ # fields, response_format, messages, tools, params
        response.rs + response/ # translation facade, SSE streaming, and usage
        tests.rs + tests/     # one module per translation concern
      codex/                  # adapter, process.rs child execution, events, tests
      config/                 # v4 public types + validation/{pools,targets,fields}
      http/                   # Axum data-plane, control-plane, and admin routes
      local_pool/             # pool admission, local /v1/messages, + llama.cpp/Strata/oMLX member probes
      metrics/                # bounded Prometheus registry, reload continuity, + live state gauges
      provider/               # registry + credential + body + readiness + external_managed
      service/                # service surface + runtime + routing + local/provider steps + control/budget + responses
      state/                  # embedded SQLite WAL state store (leases, quotas, cooldowns, overrides, usage)
      bounded_response.rs     # shared bounded upstream response reader
      http_support.rs         # limits, per-client rate limiting, response guards
      net_guard.rs            # CIDR parsing, connect-time DNS IP guard, local pooled client
      policy.rs               # privacy, session/job/exclusion/anthropic-beta headers, tiered route planning
      process_group.rs        # process-group isolation and termination for children
      queue.rs                # bounded priority semaphore for timed concurrency waiting
      quota.rs                # quota evaluation, squeeze curves, sandboxed quota_command
      resource_group.rs       # shared hardware concurrency/lane groups & loaded-model affinity
      test_support.rs         # Unix executable fixtures shared by tests
      time_util.rs            # std RFC 3339 timestamps & rate-limit reset header parsing
      transport.rs            # credential-isolated local/cloud HTTP & SSE proxy
      unknown_types.rs        # process-global skipped-unknown-upstream-type counter
      usage_tap.rs            # zero-prompt-logging JSON/SSE passive token accounting
tests/
  gateway.rs                  # consolidated v3 + v4 control-plane & routing integration suites (tests/gateway_suite/)
  main_process.rs             # executable exit, startup, and SIGTERM contracts
  source_hygiene.rs           # cfg-gate and source-layout conventions
```

Keep every Rust source and test file below 600 lines and never above 800. Split
by responsibility before adding a second concern. The first level under `src/`,
`gateway/`, `fabric/`, and `tests/` names every file except `mod.rs` and the
`*_tests.rs` test modules; deeper entries are prose summaries.
`tests/source_hygiene.rs` keeps that statement true for `AGENTS.md` itself.

## Development workflow

1. write a failing test;
2. run it and verify RED;
3. implement the complete typed behavior;
4. rerun focused tests;
5. format and refactor while green;
6. run the full repository quality gate;
7. run `/simplify` before any code commit.

Required branch gate:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features
cargo test --doc --all-features
cargo doc --all-features --no-deps
cargo audit
just mutants
```

### Cleanup decisions (2026-09-04)

- Consolidate overlapping tests by retaining their unique assertions in the
  strongest contract test. Keep process cleanup, credential isolation, privacy,
  and response-commit boundaries explicit.
  Retain direct-service assertions when HTTP middleware can mask a service
  fault, such as supplying a missing request ID on its behalf.
- Use isolated instances of the production unknown-type counter implementation
  in tests. Production remains process-global; no retry loops or global resets.
- Preserve the body reader's zero-copy single-chunk path and bounded coalescing.
  Benchmarks confirmed its allocation benefit; consolidate boundary tests instead
  of replacing it with an always-copying or per-frame-retaining collector.
- Member ordering snapshots load once, then sorts borrowed members by load,
  priority, and unique rotation. Filter saturated members eagerly after sorting;
  changing that timing can change a mixed pool's governing rejection.
- Provider runtimes have one registry owner; use `Box`, retaining `Arc` only for
  resources actually shared across requests.
- The crate defines no feature variants. Run all targets and explicit doctests
  once per compiler, and avoid duplicate branch-push and pull-request CI runs.
- Mutation validation requires the working tree to match the index. Hooks refuse
  to rewrite or stage files. Remote upload, sweep, and artifact copying are
  serialized per checkout. Transfers retain a lock until they stop, including
  after loss of the controlling SSH session. Cleanup watchers retain the active
  lock through process-group cleanup; their timer children close both lease
  descriptors so an interrupted watcher cannot leave a timer holding the lock.

### Mutation testing

`cargo-mutants` is wired into `.githooks/pre-commit` (diff-scoped), the justfile,
and CI. Enable the hook with `git config core.hooksPath .githooks`.

Test-only helper functions in test code belong inside a module gated with the
exact attribute `#[cfg(test)]`. cargo-mutants recognizes only that literal gate
as scaffolding: `#[cfg(all(test, unix))]` is not recognized, so helpers under
it are mutated and reported as surviving production mutants. Put `#[cfg(unix)]`
on the individual items instead. Never use a mutants-skip attribute on
production code to hide a survivor.

Platform-specific production code has the mirror-image problem: a
`#[cfg(not(unix))]` module is never compiled on the Unix hosts that run the
sweep, so every mutant inside it reports missed without any test being at
fault. Express platform differences as cfg'd blocks inside shared,
always-compiled functions, as `process_group.rs` does.

Ordinary CI inspects the pull-request diff before allocating the mutation
runner and skips mutation testing on `push` to `main` (eliminating duplicate
post-merge sweeps). On `pull_request`, changes to non-test production code under
`src/` run diff-scoped (`--in-diff`), split cleanly between library targets and
`src/main.rs`; if a production diff has zero mutable lines (e.g., visibility
widening for a repair) alongside changed unit tests, CI falls back to `--file`
on the tests' owning production file(s). Unit-test-only PRs (inline tests or
mapped sibling modules under `src/`, including `*_tests.rs`, `<mod>/tests.rs`,
`<mod>/mutation_tests.rs`, `<mod>/tests/*.rs`, and `<mod>_tests/*.rs`) run
`--file` on their owning production file(s). Docs, dependencies, and
cross-cutting test/fixture-only PRs skip on the PR rather than escalating to a
full sweep. One Python classifier (`scripts/mutants_scope.py`) owns this policy
and `scripts/mutants_ci.py` executes the split passes and merges repair reports;
Git fixture checks run with workflow tests rather than in every Cargo mutation
test invocation. Manual dispatch and the monthly schedule on the fifth at 09:17
UTC always run the full library + binary sweep. Scheduled and manual runs omit
ordinary CI jobs. Failures retain only the three bounded repair reports for
Jobsy's `octoroute-mutation-repair` job, which repairs the survivors through a
draft pull request on the sixth.

- `.cargo/mutants.toml` configures library mutation (`exclude_globs =
  ["src/main.rs"]`, `additional_cargo_args = ["--lib", "--test", "gateway"]`),
  `test_tool = "nextest"` (fail-fast per mutant), and `profile = "mutants"`
  (`debug = 0`, keeping incremental compilation while `sccache` caches external
  dependencies). `.cargo/mutants-bin.toml` covers `src/main.rs` separately with
  `--bins --test main_process` so library mutants skip compiling and linking
  the executable and process suite, and `tests/source_hygiene.rs` is always
  excluded. `scripts/mutants-run.sh` uses `--minimum-test-timeout 15`.
- The verdict is `missed.txt`, not the exit code: cargo-mutants returns exit 3
  (Timeout) in preference to exit 2 (FoundProblems). `scripts/mutants-run.sh`
  owns that decision.
- Scratch copies go beside the checkout via `TMPDIR`, never in the system temp
  dir, because a killed run strands multi-GB tree copies in a tmpfs. Process
  fixtures (such as `endless-codex`) self-bound to 30 seconds so killed runs do
  not strand infinite spinners.
- Fix a survivor by making a test discriminate, never by excluding the mutant.
  A mutation that genuinely cannot be observed marks dead code to delete.
- Every mutation workload runs on homelab-1 as the `octoroute-mutants` role. CI sweeps run on that role's runner (`runs-on: [self-hosted, linux, x64, homelab-1, octoroute-mutants]`) and never for pull requests from forks. `scripts/mutants-remote.sh` offloads hook and `just mutants` runs there through `scripts/mutants-ai1-transport.sh`, which sends every command through homelab-1's sandboxed `offload.py`, and falls back to a local run with a warning when homelab-1 is unreachable. Hosted and laptop runs serialize on `/srv/ci/fleet/octoroute-mutants/home/host.lock`, homelab-1's CI slice bounds their CPU and memory, and the role's `sccache` caches dependency compilations across workers. The five scripts are drep's (`~/dev/drep/scripts/`): keep them in step with it, changing only the role default.
- Entrypoint mutation qualification, 2026-08-28: unit tests in `src/main.rs`
  pin exact artifact writes, the `AlreadyExists` remap and non-remapped I/O
  errors, and parseable config generation without overwrite. Process tests in
  `tests/main_process.rs` pin non-zero prefixed startup errors and prove the
  server remains live until SIGTERM, then exits cleanly. The process fixture
  polls separate startup, liveness, and shutdown deadlines, uses an
  OS-assigned listen port, makes every network upstream unreachable on
  loopback port zero, and points Codex at a nonexistent executable.
  Hand-applying each of the six `src/main.rs` mutations makes its named
  discriminator fail; the two process tests also pass 20 consecutive runs
  without synthetic load.
- Final full-tree survivor qualification, 2026-08-28: the local-pool mutation
  test drives four admissions through three members, pins the `0, 1, 2, 0`
  rotation, and asserts that the stored cursor wraps instead of growing
  unbounded. The Anthropic UTF-8 truncation test covers both an exact emoji
  boundary and a limit inside that emoji; the redundant `end > 0` guard was
  removed because byte index zero is always a character boundary and its
  `>=` mutant was equivalent. Member and provider concurrency defaults are
  both one, so their literal-one return mutants were equivalent too; raw
  values now remain optional until validation applies the documented
  constants, and one omitted-field table pins both concurrency defaults plus
  the 30-second provider readiness timeout. The OpenAI provider-body test pins
  both sides of reasoning-default injection: it applies only when neither
  caller reasoning control is present. These restructures preserve runtime
  behavior and remove equivalent mutation sites rather than excluding them.

Wiremock tests bind loopback listeners. Config fixtures go through
`config_with`/`config_with_first`, which assert their anchor text is present: a
plain `str::replace` whose anchor has moved silently becomes a no-op and the
test then passes against an unmodified config.

Mutation-workflow test fixtures that capture a subprocess pipe close it after
stopping and reaping the child. Run the Python workflow suite with
`-W error::ResourceWarning` to catch leaked pipes.
The custom mutation-runner labels are listed in `.github/actionlint.yaml` so
local workflow lint checks the same runner names that GitHub uses.

## Observability and safety

Use only bounded enum-derived metric labels. Never use prompts, arbitrary client
models, credentials, or raw errors as labels.

Gateway response headers: `X-Octoroute-Destination`, `X-Octoroute-Reason`,
`X-Octoroute-Route`, `X-Octoroute-Target`, `X-Octoroute-Upstream`,
`X-Octoroute-Pool`, `X-Octoroute-Member`, and `X-Octoroute-Model-Revision`
(local responses), `X-Octoroute-Provider` (cloud responses),
`X-Octoroute-Session` (pinned sessions), `X-Octoroute-Reset-At`
(budget/cooldown rejections), `X-Octoroute-Request-Id`, and `X-Request-Id`.

Metric families:

- `octoroute_fabric_runtime_info{config_version,provider_runtime}`
- `octoroute_fabric_pool_enabled{pool}`
- `octoroute_fabric_provider_enabled{provider}`
- `octoroute_fabric_pool_admissions_total{pool,state}`
- `octoroute_fabric_pool_fallbacks_total{pool,trigger}` - the signal that local
  capacity is spilling to cloud
- `octoroute_fabric_provider_admissions_total{provider,state}`
- `octoroute_fabric_provider_responses_total{provider,outcome}`
- `octoroute_fabric_provider_fallbacks_total{provider,trigger}`
- `octoroute_fabric_provider_probes_total{provider,state}`
- `octoroute_fabric_routing_duration_seconds` - admission and probes for every
  step that attempts admission, rejected steps included, excluding the upstream
  call. Observing only admitted steps silences the histogram during an outage
- `octoroute_fabric_unknown_upstream_types_total{adapter}`
- `octoroute_fabric_tokens_total{target,kind}`
- `octoroute_fabric_provider_quota_used_pct{provider,window}`
- `octoroute_fabric_provider_quota_cap_pct{provider,window}`
- `octoroute_fabric_provider_quota_stale{provider}`
- `octoroute_fabric_provider_cooldown_active{provider}`
- `octoroute_fabric_target_active_sessions{target}`

Safe logs may contain request IDs, bounded route reason/destination, status
class, and timing. They must never contain request bodies, Authorization
headers, keys, or raw invalid configuration lines. `GatewayRequest` and
`PoolLease` carry redacting `Debug` impls so a stray `?request` cannot leak a
prompt or a member credential.

## V4 architecture decision

- **Choice:** upgrade Octoroute from a stateless per-request proxy into a
  session-, capacity-, and quota-aware inference fabric (`config_version = 4`,
  clean break with no v3 compatibility shim).
- **State:** single primary instance backed by embedded SQLite in WAL mode
  (`rusqlite`, `bundled`) persisting lane leases, multi-window quota snapshots,
  reactive 429 cooldowns, TTL/until-reset admin overrides, and zero-prompt
  passive/reported token usage events.
- **Protocols & hybrid fleet:** keep `/v1/chat/completions` (and `codex_cli`
  for headless one-shot jobs), add native passthrough on `/v1/messages` and
  `/v1/responses`, and track non-proxied `external_managed` native CLIs in the
  same lane/quota/usage engine.
- **Sessions & routing:** default `pin_policy = "strict"` (never silently
  switch model/provider mid-session), explicit `POST /v1/leases` + implicit
  Turn-1 `X-Octoroute-Session`, ordered `[[routing.routes.tiers]]` with
  deterministic per-tier strategies (`ordered`, `most_headroom`,
  `soonest_reset_headroom`, `least_lanes`), bounded priority queueing, and
  `admit_cap_pct` / `hard_cap_pct` hysteresis with declarative squeeze curves.
- **Homelab & security:** pluggable `probe_mode` (`llama_cpp`, `strata`, `omlx`,
  `openai_compatible`), shared hardware `resource_groups`, connect-time DNS/IP
  CIDR guard (`trusted_local_cidrs`, `local_ca_cert_path`), scoped static
  `[[server.clients]]` (`inference` / `orchestrator` / `admin`), atomic
  `SIGHUP` + `POST /v1/admin/reload`, and thin CLI control-plane subcommands.
- **Decision date:** 2026-11-29.

The detailed design is `docs/plans/octoroute-v4-session-budget-fabric.md`.

## V3 architecture decision

- **Choice:** replace the v2 single-local/OpenRouter gateway with an ordered
  fabric of local pools and providers.
- **Routing:** configuration only. The v2 semantic classifier, calibration
  command, capability card, trajectory evidence, and session latch are removed.
- **Transport:** direct bounded JSON and opaque streaming HTTP proxying, with
  explicit translation for the Anthropic and Codex protocols.
- **Privacy:** local-only intent never reaches a provider, enforced by filtering
  the plan rather than by a runtime check the executor could forget.
- **Fallback:** work spills to the next step only before response commitment.
- **Release:** breaking `3.0.0` with `config_version = 3`; no v2 compatibility
  layer.
- **Decision date:** 2026-08-27.

The detailed design is `docs/plans/octoroute-v3-tiered-inference-fabric.md`.
The production hardening contract is `docs/security.md`.

## Laptop development profile

- `config.laptop.toml` binds Octoroute to `127.0.0.1:8081` and routes local work
  to `http://127.0.0.1:8080`, a llama.cpp server on the same workstation.
- The ignored `.env` beside the configuration holds `OCTOROUTE_API_KEY` and
  provider credentials; never print or commit them.
- Start with `cargo run --release -- --config config.laptop.toml`.

## Scheduled maintenance

Jobsy on homelab-ai-1 runs this repository's scheduled maintenance as a weekly dependency-security job and a weekly improvement job. Each works in a fresh checkout of main and opens a draft pull request from a `jobsy/` branch. Mutation testing runs in CI on the pull request, scoped by the mutation policy above.

A daily Jobsy review job reviews each open `jobsy/` pull request against this file, fixes it on its own branch when it is not solid, and merges it with a merge commit once every check on the reviewed head has passed; Jobsy refuses the merge otherwise. A weekly Jobsy release job decides under the release rules in this file whether the merged work warrants a release, and if so opens a `jobsy/release/` pull request that bumps the version and moves the changelog entries. When that pull request merges, Jobsy pushes the annotated tag `vX.Y.Z` on the merge commit, and `publish-crate.yml` publishes that commit to crates.io through trusted publishing; `release.yml` builds the GitHub release from the same tag. `publish-crate.yml` runs in the `release` environment, which deploys only from `v*` tags; a repository ruleset lets only admins create, move or delete a `v*` tag, and the crate's crates.io trusted publisher requires the environment. No Jobsy job pushes main directly or publishes from its own host.

Maintenance decisions that still hold:

- Dependabot checks Cargo and GitHub Actions for version updates weekly, Saturday at 9:00 PM America/Los_Angeles. Scheduled version updates exclude semver-major releases; this exclusion does not apply to Dependabot security updates.
- The 2026-09-19 maintenance release preserved PR #21's reviewed lockfile
  update and added a direct `rustls >=0.23.45` manifest floor. A lockfile-only
  security update is insufficient when published library consumers could
  otherwise resolve a vulnerable transitive version.
- Runtime security fixes warrant a patch release; docs/test/CI/dev-only changes
  do not.
- Linked runtime dependency correctness fixes (such as HTTP parsing and header
  validation) also warrant a patch release even when security audits are clean.
  Describe the actual fixes without claiming an unreported security advisory.
- Mutation checkout depth expressions must return string literals (`'0'` /
  `'1'`): numeric zero is falsy in GitHub expressions and loses the diff base.
- GitHub Actions use immutable commit pins with human-readable release comments,
  read-only default permissions, and pinned installer versions.

### Weekly Codex maintenance

**Octoroute Weekly PRs, Release & Deployment**
(`octoroute-weekly-maintenance-release`) is a local Codex automation for this
repository. It runs Sundays at noon America/Los_Angeles. Its saved configuration
owns the schedule and operating instructions.

Steve's standing approval covers these actions on each scheduled run.

- Fast-forward a clean local `main`, review open PRs, and push bounded repairs
  to eligible PR branches. Close demonstrably stale or superseded PRs. Merge
  needed changes only after resolving confirmed findings and verifying that
  CI passed on the exact reviewed head. Preserve unrelated work in an isolated
  checkout and land repository changes through PRs.
- Prepare or finish a warranted patch release through a version and changelog
  PR. After package verification, CI, and merge, push an annotated `vX.Y.Z`
  tag on the release merge commit. Let GitHub Actions publish through the
  existing trusted publishing workflow and verify the crate and all four
  release archives.
- Upgrade the existing running instance in place with a verified release and
  restart that service once its host, service, artifact, and listener are
  recorded in the saved job or an accepted deployment record. Preserve the
  live configuration and credentials. Keep a verified rollback copy and check
  the running version, health, authenticated readiness, routes, metrics, and
  routing canaries after restart. Restore and verify the previous version if
  these checks regress. Until a target is confirmed, report deployment as
  blocked. See [deployment and canary procedure](docs/deployment.md).

The accepted existing gateway is homelab-1 (`192.168.68.73`),
`octoroute.service`, `/opt/octoroute/bin/octoroute`, listening on
`127.0.0.1:8081`. The homelab repository's
`hosts/homelab-1/octoroute/README.md` owns its installation, policy and rollback
record. Verify that record and the live instance before each upgrade, preserve
its private dotenv and configuration, and use the release-matched v4 canary.

Jobsy continues its dependency-security, weekly improvement, daily PR review,
and weekly release schedules. The Codex job reuses existing Jobsy PRs, release
tags, and CI evidence. Before editing, closing, or merging Jobsy-owned work,
confirm the relevant job is idle and re-read the head and status immediately
before the write. Check release-job activity before opening a release PR or
pushing a tag, and prefer completing an eligible release PR. Defer a write
when ownership or concurrent activity is unclear.

Use current primary documentation for Axum, reqwest, OpenRouter, Anthropic, and
llama.cpp contracts. Check an appropriate MCP first; if none is available, use
official upstream documentation.
