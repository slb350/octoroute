# Development

Octoroute supports Rust 1.90 and stable Rust. The repository keeps one v4
runtime (`config_version = 4`); there is no v3 version-dispatch compatibility
path.

## Checks

Run the same gates as CI:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
cargo test --locked --doc --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --locked --all-features --no-deps
cargo audit --deny warnings
just mutants
```

The repository has no `benches/` directory and no `[[bench]]` target, so there
is no benchmark step. Ordinary CI runs diff-scoped mutation testing
(`--in-diff`) on pull requests that change production code under `src/`, split
between library targets (`.cargo/mutants.toml`, `--lib --test gateway`) and the
binary entrypoint (`.cargo/mutants-bin.toml`, `--bins --test main_process`).
Unit-test-only pull requests run `--file` on their owning production file(s);
pushes to `main` and docs/dependency/cross-cutting-test-only PRs skip mutation
testing instead of escalating to a full sweep. Manual dispatch and the monthly
run on the fifth day always sweep both the library and binary targets. A failed
run retains only its merged, bounded mutation repair evidence; the following
day's Jobsy `octoroute-mutation-repair` job fixes survivors through a draft
pull request, which Jobsy's daily review job merges only after every check
passes.
`just mutants` remains the explicit full sweep (running library then binary
passes). Like the hook, it runs on homelab-1 as the `octoroute-mutants` role
and falls back to a local run with a warning when homelab-1 is unreachable. CI
sweeps run on that role's runner and never for pull requests from forks.

`just check` runs clippy, formatting, and the mutation workflow tests. `just test` runs the tests,
`just mutants` the mutation sweep, and `just validate` all of them. The focused
integration tests cover the gateway HTTP contract, v4 control-plane and routing
contracts, executable lifecycle, and source hygiene. `just test-integration`
discovers every integration-test target.
The crate has no feature variants; doctests run separately from `--all-targets`.

CI inspects the complete diff before installing mutation tooling. Branch pushes
do not duplicate pull-request runs.

The pre-commit gate refuses unstaged or untracked inputs and leaves formatting
changes for you to review and stage. A remote run holds homelab-1's host lock, shared with CI sweeps, from source upload through result copying, and mirrors results back only after proving they came from that run.

## Source layout

```text
src/
  cli.rs
  client.rs
  lib.rs
  main.rs
  telemetry.rs
  gateway/
    auth.rs
    env.rs
    http_client.rs
    request.rs
    fabric/
      anthropic/
      codex/
      config/
      http/
      local_pool/
      metrics/
      provider/
      service/
      state/
      bounded_response.rs
      http_support.rs
      net_guard.rs
      policy.rs
      process_group.rs
      queue.rs
      quota.rs
      resource_group.rs
      test_support.rs
      time_util.rs
      transport.rs
      unknown_types.rs
      usage_tap.rs
```

The `fabric` module owns all runtime routing, state persistence, quota
evaluation, and dispatch. `auth`, `env`, `http_client`, and `request` are
protocol and security primitives shared by that one implementation. Keep every
Rust source and test file below 600 lines (and never above 800).

## Testing boundaries

Unit and integration coverage should preserve these invariants:

- unknown request fields survive destination model rewriting across chat,
  native `/v1/messages` (including validated `anthropic-beta` passthrough), and
  native `/v1/responses` (with provider defaults);
- malformed or unsupported content is not admitted locally;
- local pool admission distinguishes disabled, incompatible, busy, unhealthy,
  context-overflow, and token-count-unavailable states across `llama_cpp`,
  `strata`, `omlx`, and `openai_compatible` probe modes, supports native
  `/v1/messages` when `"messages"` is declared in `capabilities`, enforces
  per-member `max_active_sessions`, and coordinates shared `resource_groups`
  concurrency and loaded-model preference;
- connect-time local IP validation rejects public IPs, `/0` CIDRs, and
  IPv4-mapped IPv6 bypasses while permitting loopback, private ranges, and
  explicit `trusted_local_cidrs`;
- member, resource-group, provider, and inbound permits remain held until
  response bodies are dropped;
- `local-only` (header, route, or client policy) removes provider targets
  before any credential resolution;
- scoped client roles (`inference`, `orchestrator`, `admin`), `allowed_routes`,
  and per-client rate limits are enforced before reading request bodies;
- strict session pinning never switches provider or model on Turns 2..N;
  opt-in `same_model_replica` rebinds `member_name` in SQLite and
  `allow_context_escalation` escalates only on `context_overflow`;
- quota windows enforce `admit_cap_pct` / `hard_cap_pct` hysteresis,
  pre-reset squeeze schedules, staleness policy, reactive 429 cooldowns
  (including admin `DELETE /v1/providers/{name}/cooldown`), and
  TTL/until-reset overrides persisted in SQLite WAL;
- retried `DELETE /v1/leases/{id}` is atomic and idempotent without
  double-counting usage or metrics, and background retention prunes inactive
  leases older than `usage_retention_days` in bounded batches;
- cached readiness resolves credentials only on refresh, coalesces concurrent
  callers, omits per-target details for unauthenticated/inference callers, and
  never includes prompt data;
- Anthropic messages, tools, `parallel_tool_calls`, `response_format`
  (`json_schema` -> `output_config.format`), reasoning, coding-harness
  ergonomics (`stream_options`, echoed `reasoning_content`, `""` tool results,
  `strict: false`), finish reasons, usage, errors, and fragmented SSE translate
  into OpenAI-compatible shapes;
- `open_router_auto` enforces `cost_tier` (`low` | `medium` | `high` | `max`)
  exclusively on `profile = "open_router_auto"`, writes the server policy
  under the plugin id the configured model reads (`auto-beta-router` for
  `openrouter/auto-beta`, `auto-router` otherwise), strips client steering
  fields from that entry, and removes a client `cost_tier`, `models`,
  `allowed_models`, and `excluded_models` from `jev-router`/`decisions-router`
  entries that would override it;
- generated `config.toml` round-trips through `FabricConfig` and live reload
  keeps the previous state on invalid configs while preserving monotonic
  Prometheus metrics, warm `loaded_model` on `resource_groups`, and live local
  HTTP clients on `PoolLease`;
- Codex child environments exclude gateway/provider secrets and every run is
  ephemeral, read-only, bounded, and contract-validated;
- each fallback class requires its matching configured trigger;
- 429 and pre-commit failures do not fall forward indiscriminately;
- committed non-retryable provider responses are returned;
- passive JSON/SSE token tapping records usage without logging prompts or
  completion text;
- safe errors do not echo TOML values, prompts, or credentials;
- generated `config.toml` round-trips through `FabricConfig` and live reload
  keeps the previous state on invalid configs;
- the complete Axum application forwards local SSE bytes opaquely.

Use WireMock for local/provider contract tests. Use a temporary fake executable
for Codex lifecycle and environment assertions. Tests should assert exact
request bodies and bounded headers, and should use zero-contact or
environment-read assertions for privacy guarantees. The OpenCode-style
Anthropic tool/SSE and Codex end-to-end cases live in `src/gateway/fabric/service_tests/`.
End-to-end v3/v4 control-plane and routing tests live under
`tests/gateway_suite/` (compiled as a single `tests/gateway.rs` binary).

Prefer one contract test with shared setup over overlapping scenarios. Preserve
unique boundary, privacy, and process assertions when consolidating tests.
Unknown-type metrics use the same counter implementation with isolated instances
in tests; production adapters retain the shared process-wide counters.

## Adding an HTTP provider adapter

Keep protocol translation isolated from the registry and executor:

1. validate protocol-specific configuration statically;
2. advertise compatibility only for verified request features;
3. resolve credentials only after selection or a body-free expired readiness
   probe;
4. prepare headers plus the first body chunk before commitment;
5. classify failures into the closed route trigger set;
6. retain permits through the response body;
7. test streaming, tools, reasoning, errors, passive usage accounting, and
   secret redaction.

OpenAI-compatible providers share one schema-preserving adapter.
Native `/v1/messages` and `/v1/responses` pass through directly to matching
protocol providers. OpenAI-to-Anthropic translation goes through the explicit
message, tool, reasoning, error, and streaming translator, because the two wire
formats differ.

## Adding a command provider

Execution providers must be compiled known kinds, never arbitrary shell
commands. The Codex adapter requires a filtered child environment, ChatGPT-
managed authentication, ephemeral non-interactive execution, bounded timeout
and output, disabled unrelated capabilities, and structured event parsing.

## Documentation

Update the generated template, configuration/API docs, runtime status, and
public integration tests in the same change as a new user-visible contract.
