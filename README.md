# Octoroute

> **End of life as of December 21, 2026.** Octoroute is no longer maintained.
> There will be no further updates, including bug fixes or security patches.

Octoroute v4 is a session-, capacity-, and quota-aware inference fabric for
local homelab pools, cloud/subscription HTTP providers, one-shot Codex CLI
workers, and non-proxied native CLI lanes behind one authenticated gateway and
embedded SQLite WAL state store.

```text
Client / Orchestrator (pi, Claude Code, OpenCode, Drep)
                         |
                         v
                    Octoroute v4
        (scoped auth, SQLite WAL, live reload)
          /              |              \
   Data plane      Control plane     Observability
 /v1/chat/completions  /v1/leases*     /health/live
 /v1/messages          /v1/budget      /health/ready
 /v1/responses         /v1/usage       /metrics
 /v1/models            /v1/providers/*/quota|override|cooldown
                       /v1/admin/reload (+ SIGHUP)
          \              |              /
   +---------------------+---------------------+
   |                     |                     |
Local pools         HTTP & Codex          external_managed
(llama.cpp,         (OpenAI, Responses,   (native CLI lane
 Strata, oMLX,       Anthropic native &    & quota tracking)
 resource_groups)    translated, Codex)
```

Routing comes from configuration plus live capacity and quota state. Octoroute
never classifies a prompt to choose a route.
`X-Octoroute-Privacy: local-only` (or a `privacy = "local_only"` route or
client policy) narrows a route before admission, so local-only traffic never
resolves provider credentials or discloses prompts to cloud targets.

## Current runtime

- **Multi-protocol data plane:** `POST /v1/chat/completions` (schema-preserving
  forwarding plus explicit Anthropic translation including `parallel_tool_calls`
  and `response_format: json_schema`, and Codex translation), native passthrough
  on `POST /v1/messages` (`Authorization: Bearer` or `x-api-key`, validated
  `anthropic-beta` passthrough, routed to `anthropic` providers or local pools
  with `"messages"` capability) and `POST /v1/responses` (with provider
  defaults), plus role/route-filtered `GET /v1/models`.
- **Persistent SQLite WAL control plane:** explicit lane leases
  (`POST/GET/DELETE /v1/leases` with optional `protocol` and `mode`,
  `POST /v1/leases/{id}/heartbeat`, per-member `max_active_sessions`, bounded
  inactive-lease pruning), unified budget table (`GET /v1/budget`), zero-prompt
  token usage summaries (`GET /v1/usage` with `route`/`until` filters and
  `error_requests`), external quota pushes (`PUT /v1/providers/{name}/quota`),
  TTL/until-reset overrides (`PUT/DELETE /v1/providers/{name}/override`),
  manual cooldown clearing (`DELETE /v1/providers/{name}/cooldown`), and live
  config reload (`POST /v1/admin/reload` and `SIGHUP`) preserving monotonic
  counters, warm `loaded_model` affinity, and live local HTTP clients.
- **Strict session pinning by default:** `pin_policy = "strict"` guarantees
  Turns 2..N of a bound session (`X-Octoroute-Session`, fallback
  `x-opencode-session`, or explicit lease) never silently switch provider or
  model. Opt-in `same_model_replica` and `allow_context_escalation` policies are
  available per route.
- **Quota hysteresis, squeeze curves, and reactive 429 cooldowns:** per-provider
  multi-window `admit_cap_pct` / `hard_cap_pct` caps, declarative pre-reset
  squeeze schedules, sandboxed `quota_command` polling, and persistent 429
  cooldown windows with `X-Octoroute-Reset-At` / `Retry-After` responses.
- **Tiered routing and priority queueing:** ordered `[[routing.routes.tiers]]`
  with deterministic strategies (`ordered`, `most_headroom`,
  `soonest_reset_headroom`, `least_lanes`), bounded priority wait queues
  (`queue_timeout_ms`, `max_queue_depth`), and per-request exclusions
  (`X-Octoroute-Exclude-Targets`, accepting `pool:<name>`, `provider:<name>`, or
  bare `<provider>` names, with `X-Octoroute-Exclude` as an alias).
- **Heterogeneous local pools and hardware groups:** pluggable `probe_mode`
  (`llama_cpp`, `strata`, `omlx`, `openai_compatible`), `context_admission`
  (`exact`, `estimate`, `skip`), local `/v1/messages` support via
  `capabilities = [..., "messages"]`, shared `resource_groups` for multi-model
  GPU concurrency and loaded-model affinity, and a connect-time DNS/IP CIDR
  guard (`trusted_local_cidrs`, optional `local_ca_cert_path`).
- **Scoped static clients:** `[[server.clients]]` with `inference`,
  `orchestrator`, and `admin` roles, optional `allowed_routes`, optional forced
  `privacy = "local_only"`, and per-client `requests_per_minute`.
- **Hybrid fleet support:** OpenAI-compatible HTTP, OpenAI Responses HTTP,
  Anthropic native/translated HTTP, HTTP provider profiles (`open_router_auto`
  with optional `cost_tier`: `low` | `medium` | `high` | `max`, and `opencode_go`
  with `x-opencode-session` forwarding and `User-Agent: octoroute/<version>`),
  locked-down one-shot `codex_cli`, and `external_managed` native CLI lanes
  (`pi` Codex, Claude Code).
- **Zero-prompt passive accounting and bounded Prometheus metrics:** in-memory
  JSON/SSE token tapping, cached bounded provider readiness probes, and
  fixed-label Prometheus exposition.

## Quick start

Requirements:

- Rust 1.90 or newer (MSRV). Development is pinned to 1.97.1 by
  `rust-toolchain.toml`; CI is authoritative for MSRV compatibility.
- At least one configured local pool member or enabled provider.
- The official Codex CLI logged in with ChatGPT when a `codex_cli` provider
  should be ready.
- At least one inbound client secret configured in `[[server.clients]]`.

Copy `.env.example` to `.env` beside `config.toml` and set the inbound key plus
credentials for providers you intend to use:

```dotenv
OCTOROUTE_API_KEY=generate-a-long-random-client-secret
OPENROUTER_API_KEY=your-openrouter-key
KIMI_API_KEY=your-kimi-key
ZAI_API_KEY=your-zai-key
OPENAI_API_KEY=your-openai-key
```

Provider credentials are resolved lazily when their route step is selected or
when an operator refreshes readiness after the cache expires. A local-only
request path never resolves them.

Generate or inspect the v4 template:

```bash
cargo run -- config
cargo run -- config --output my-config.toml
```

Start the gateway:

```bash
cargo run --release -- --config config.toml
```

For a same-workstation deployment using `http://127.0.0.1:8080`, use
`config.laptop.toml`.

## Control-plane CLI

The binary ships thin HTTP client subcommands for orchestrators and operators.
Target a running daemon with `--url` (defaulting to `OCTOROUTE_URL`, then
`server.host:port` from `--config`, then `http://127.0.0.1:8081/`) and select a
bearer secret by environment variable name with `--api-key-env` (never a raw
secret on the command line; defaults to `OCTOROUTE_ADMIN_KEY`,
`OCTOROUTE_ORCHESTRATOR_KEY`, `OCTOROUTE_API_KEY`, or configured clients from
the process environment and optional `.env` beside `--config`). Pass `--json`
for compact raw JSON output.

```bash
octoroute check --config config.toml
octoroute budget
octoroute lease acquire --route auto-route --protocol chat_completions --mode proxy --job slice-42 --ttl 1800
octoroute lease heartbeat <lease-id> --ttl 1800
octoroute lease list
octoroute lease get <lease-id>
octoroute lease release <lease-id> --outcome ok
octoroute quota push kimi --window weekly --used-pct 42.5 --resets-at 2026-12-06T00:00:00Z
octoroute override set kimi --admit-cap 95 --hard-cap 98 --ttl 3600 --reason "pre-reset burst"
octoroute override set kimi --drain --until-reset
octoroute override clear kimi
octoroute cooldown clear kimi
octoroute reload
octoroute usage --route auto-route --since 2026-11-29T00:00:00Z --until 2026-12-02T00:00:00Z
```

See [CLI subcommands](docs/api-reference.md#cli-subcommands) for all flags and
token-reporting options.

## Virtual models

The repository template exposes:

| Model | Route contract |
| --- | --- |
| `auto` | Alias for the configured `routing.default_model` |
| `auto-route` | Local pools first, then tiered providers |
| `worker` | Local worker pool only (`local_only`) |
| `supervisor` | Optional local supervisor, then configured providers |
| `local` | Local pools only (`local_only`) |
| `cloud-sota` | Provider-only escalation (`cloud_only`) |

Virtual names and physical targets are configuration. A client never needs a
pool member URL or provider credential.

Example chat completion with strict session pinning:

```bash
curl http://127.0.0.1:8081/v1/chat/completions \
  -H "Authorization: Bearer $OCTOROUTE_API_KEY" \
  -H "X-Octoroute-Session: worker-session-1" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "worker",
    "messages": [{"role": "user", "content": "Explain this Rust error"}],
    "stream": true
  }'
```

Force any cloud-eligible route to remain local:

```bash
curl http://127.0.0.1:8081/v1/chat/completions \
  -H "Authorization: Bearer $OCTOROUTE_API_KEY" \
  -H "X-Octoroute-Privacy: local-only" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "auto",
    "messages": [{"role": "user", "content": "Private prompt"}]
  }'
```

If no local target can accept the request, Octoroute returns an error without
contacting a provider.

## Fallback contract

Each route opts into a subset of these bounded triggers (before first-byte
response commitment only; pinned turns respect `pin_policy`):

- `busy`
- `unhealthy`
- `context_overflow`
- `incompatible`
- `rate_limited`
- `precommit_failure`
- `budget_exhausted`
- `unauthenticated`

Local tiers must precede provider tiers. A rate limit or quota rejection falls
forward only when `rate_limited` or `budget_exhausted` is configured; a
transport or upstream server failure falls forward only when
`precommit_failure` is configured. `unauthenticated` is outside the default set
so an expired key surfaces instead of silently redirecting traffic and spend.
Other committed provider responses are returned to the client.

## Response headers

Successful routed responses include this bounded identity:

- `X-Octoroute-Destination: local|cloud`
- `X-Octoroute-Reason: local_pool|provider`
- `X-Octoroute-Upstream: pool/member` for local work, or the provider name
- `X-Octoroute-Route`
- `X-Octoroute-Target: pool:name|provider:name`
- `X-Octoroute-Pool` and `X-Octoroute-Member` for local work
- `X-Octoroute-Provider` for provider work
- `X-Octoroute-Model-Revision` for local work
- `X-Octoroute-Session` when bound to a session/lease
- `X-Octoroute-Reset-At` on budget or cooldown rejections (alongside `Retry-After`)
- `X-Octoroute-Request-Id` and `X-Request-Id`

Unknown request fields remain intact inside the gateway. Local, OpenAI-compatible
HTTP, and native `/v1/messages` and `/v1/responses` passthrough preserve them
except for destination-owned model/default policy fields; OpenAI-to-Anthropic
translation and Codex use explicit adapters.

## Operations

| Endpoint | Role / Auth | Purpose |
| --- | --- | --- |
| `POST /v1/chat/completions` | `inference`+ | Routed chat completion or SSE |
| `POST /v1/messages` | `inference`+ | Native Anthropic Messages passthrough (`Bearer` or `x-api-key`) |
| `POST /v1/responses` | `inference`+ | Native OpenAI Responses passthrough |
| `GET /v1/models` | `inference`+ | Virtual model IDs filtered by client `allowed_routes` |
| `POST/GET /v1/leases` | `orchestrator`+ | Acquire or list active session/lane leases |
| `GET/DELETE /v1/leases/{id}` | `orchestrator`+ | Inspect or release a lease (with optional outcome/usage) |
| `POST /v1/leases/{id}/heartbeat` | `orchestrator`+ | Extend lease TTL |
| `GET /v1/budget` | `orchestrator`+ | Unified provider/pool quota, lane, cooldown, and override snapshot |
| `GET /v1/usage` | `orchestrator`+ | Filtered token usage aggregates |
| `PUT /v1/providers/{name}/quota` | `orchestrator`+ | Push observed quota window percentages and reset times |
| `PUT/DELETE /v1/providers/{name}/override` | `admin` | Set or clear TTL/until-reset quota overrides |
| `DELETE /v1/providers/{name}/cooldown` | `admin` | Clear an active reactive 429 cooldown |
| `POST /v1/admin/reload` | `admin` | Atomically validate and reload configuration (also `SIGHUP`) |
| `GET /metrics` | `admin` | Bounded Prometheus exposition |
| `GET /health/live` | None | Process liveness (`config_version: 4`) |
| `GET /health/ready` | None (`orchestrator`+ for detail) | Cached aggregate readiness; per-target breakdown requires `orchestrator`+ |
| `GET /health` | None | Readiness alias |

See [configuration](docs/configuration.md), [API reference](docs/api-reference.md),
[architecture](docs/architecture.md), [observability](docs/observability.md),
[security](docs/security.md), [deployment](docs/deployment.md), and
[development](docs/development.md).

## Development

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
cargo test --locked --doc --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --locked --all-features --no-deps
cargo audit --deny warnings
./scripts/mutants-run.sh
```

Ordinary CI inspects the pull-request diff before allocating the mutation
runner and skips mutation testing on `push` to `main` (eliminating duplicate
post-merge sweeps). On `pull_request`, changes to non-test production code under
`src/` run diff-scoped (`--in-diff`), split cleanly between library targets
(`.cargo/mutants.toml`, `--lib --test gateway`) and `src/main.rs`
(`.cargo/mutants-bin.toml`, `--bins --test main_process`); unit-test-only PRs
run `--file` on their owning production file(s), while docs, dependency, and
cross-cutting test/fixture-only PRs skip mutation testing rather than escalating
to a full sweep. Manual dispatch and the monthly schedule on the fifth day
sweep both the library and binary targets. Failures retain bounded reports
for reference. Automated repair PRs have stopped.
`just mutants` (or `./scripts/mutants-run.sh`) remains the explicit local
equivalent.

The v4 implementation and design contract are tracked in
[the v4 design](docs/plans/octoroute-v4-session-budget-fabric.md).

License: MIT.
