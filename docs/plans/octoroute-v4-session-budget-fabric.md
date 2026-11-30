# Octoroute v4: Session-, Capacity-, and Quota-Aware Inference Fabric

Status: implemented on `feat/v4-session-budget-fabric`, targeting `v4.0.0`

## Goal

Upgrade Octoroute from a stateless per-request proxy (v3) into a reusable
**session-, capacity-, and quota-aware inference fabric** for coding agents,
Subagent-Driven Development (SDD), Software Factories (`pi`, Claude Code,
OpenCode), headless reviewers (Drep), and heterogeneous homelab inference
fleets (llama.cpp, Strata, oMLX, llama-swap).

```text
  pi / Claude Code / SDD / Software Factory / OpenCode / Drep
                             |
         +-------------------+-------------------+
         |                                       |
  Control plane (orchestrator/admin)      Data plane (inference)
  - POST/GET/DELETE /v1/leases            - POST /v1/chat/completions
  - GET /v1/budget                        - POST /v1/messages (Anthropic)
  - GET /v1/usage                         - POST /v1/responses (OpenAI)
  - PUT /v1/providers/{name}/quota        - GET  /v1/models
  - PUT/DELETE /v1/providers/{name}/override
  - POST /v1/admin/reload (+ SIGHUP)
                             |
                       Octoroute v4
                   (SQLite WAL state DB)
                             |
         +-------------------+-------------------+
         |                   |                   |
   Local pools        HTTP / Codex CLI    external_managed
   (llama.cpp,        providers           native CLI lanes
    Strata, oMLX,     (OpenAI, Anthropic, (pi Codex, Claude
    resource_groups,   429 cooldowns,      Code tracked for
    CIDR DNS guard)    quotas/squeezes)    lanes & budget)
```

## Responsibility boundary

### Harnesses remain the agent control plane

`pi`, Claude Code, OpenCode, and Software Factories own:

- task decomposition and scheduling;
- choosing role (`worker`, `reviewer`, `supervisor`), privacy, and
  `exclude_targets` (e.g., excluding the authoring provider on review);
- git worktrees, sandboxing, tool loops, rule scans (`printenv`, `/tmp`,
  subagent loops), merges, and quality scorecards;
- escalating or retrying failed work.

Octoroute never inspects prompts for task classification, never logs request or
response bodies, and never manages git state or agent tool execution.

### Octoroute owns the inference and capacity plane

Octoroute owns:

- provider credential isolation and scoped static client keys;
- homelab pool probing (`llama_cpp`, `strata`, `omlx`, `openai_compatible`),
  shared hardware `resource_groups` with loaded-model affinity, and
  connect-time CIDR IP verification for `local-only` privacy;
- bounded priority queueing (`queue_timeout_ms`, `max_queue_depth`);
- reactive 429 cooldowns, persistent quota windows, soft/hard cap hysteresis,
  declarative reset-window squeeze schedules, TTL-bounded runtime overrides,
  and live config reload;
- lane admission (`max_active_sessions`) and strict mid-session pinning across
  both proxied and `external_managed` native-CLI targets;
- deterministic tiered selection (`ordered`, `most_headroom`,
  `soonest_reset_headroom`, `least_lanes`);
- native passthrough on `/v1/chat/completions`, `/v1/messages`, and
  `/v1/responses`, plus hardened OpenAI->Anthropic and `codex_cli` adapters;
- stream-tapped passive token accounting (zero prompt text) and bounded
  Prometheus observability.

## Clean-slate `config_version = 4`

Octoroute v4 accepts only `config_version = 4` (no v3 compatibility shim,
matching the v2->v3 release discipline). Unknown fields fail closed and parse
errors never echo raw configuration values.

### Scoped authentication (`[[server.clients]]`)

Static credentials referenced solely by `api_key_env` (no ephemeral token
minting; constant-time SHA-256 verification). Each client declares:

- `name`: validated identifier (`1..=128` ASCII `[A-Za-z0-9._-]`)
- `api_key_env`: environment variable name
- `role`: `"inference" | "orchestrator" | "admin"`
  - `inference`: `/v1/chat/completions`, `/v1/messages`, `/v1/responses`, `/v1/models`
  - `orchestrator`: inference endpoints + `/v1/leases*`, `GET /v1/budget`, `GET /v1/usage`, `PUT /v1/providers/{name}/quota`, authenticated `/health/ready` breakdown
  - `admin`: orchestrator endpoints + `PUT/DELETE /v1/providers/{name}/override`, `POST /v1/admin/reload`, `GET /metrics`
- `allowed_routes` (optional): restricts the client to named virtual routes (plus `auto` only when `default_model` is in `allowed_routes`)
- `privacy` (optional): `"local_only"` forces local-only narrowing on every request from this client
- `requests_per_minute` (optional): per-client fixed-window RPM overriding `server.requests_per_minute`

Inbound authentication accepts `Authorization: Bearer <key>` on all protected
endpoints, and additionally accepts `x-api-key: <key>` on `POST /v1/messages`
for native Anthropic SDK / Claude Code compatibility. If both headers are
present, they must match or the request is rejected with `401`.

### Server & network settings (`[server]`)

- `host`, `port`, `max_request_bytes`, `request_body_timeout_ms`,
  `max_header_bytes`, `max_in_flight`, `requests_per_minute` (retained from v3)
- `state_db`: path to SQLite WAL database (default: sibling `octoroute-state.sqlite`, or `:memory:` in tests)
- `usage_retention_days`: positive integer, default `30`, max `3650`
- `trusted_local_cidrs`: optional list of CIDR blocks (e.g. `["100.64.0.0/10"]` for Tailscale) added to the always-trusted local set (`127.0.0.0/8`, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `169.254.0.0/16`, `::1/128`, `fc00::/7`, `fe80::/10`)
- `local_ca_cert_path`: optional PEM bundle loaded **only** into the dedicated pooled local HTTP client

### Hardware resource groups (`[[fabric.resource_groups]]`)

Multiple local pools targeting one physical host (e.g., Mac Studio or `ai-1`)
reference a shared resource group:

- `name`: validated identifier
- `max_in_flight`: shared simultaneous turn bound across all pools referencing this group
- `max_active_sessions` (optional): shared lane bound across all pools referencing this group
- `prefer_loaded_model`: boolean (default `true`); tracks the last admitted model on the group and prefers a member whose group already has that model warm when breaking ties

### Local pools (`[[fabric.local_pools]]`)

Extends v3 pools with:

- `probe_mode`: `"llama_cpp"` (default) | `"strata"` | `"omlx"` | `"openai_compatible"`
  - `llama_cpp`: `/health` (`{"status":"ok"}`), `/slots?fail_on_no_slot=1`, `/v1/chat/completions/input_tokens`
  - `strata` / `omlx` / `openai_compatible`: configurable `health_path` (default `health` for strata/omlx, `v1/models` for generic), optional `status_path` (`v1/status` for strata/omlx) that accepts 2xx and detects explicit busy signals (`busy: true` or `queue_full: true` or `503`), and Octoroute semaphore admission
- `context_admission`: `"exact"` (default for `llama_cpp`) | `"estimate"` (default for non-`llama_cpp`; conservative `ceil(body_bytes / 3) + output + safety <= context_window`) | `"skip"`
- `queue_timeout_ms`: optional wait bound (default `0` = fail-fast, max `300_000`)
- `max_queue_depth`: optional queued waiter cap (default `64`, max `10_000`)
- Per member:
  - `base_url`: HTTP or HTTPS URL; **hostnames allowed** and verified at **socket connect time** by a custom `reqwest::dns::Resolve` guard against `trusted_local_cidrs` + always-trusted local ranges (preventing DNS rebinding from ever escaping the local trust boundary)
  - `resource_group`: optional name referencing `fabric.resource_groups`
  - `max_in_flight`: concurrent HTTP turns (default `1`)
  - `max_active_sessions`: concurrent pinned lanes (optional; defaults to `max_in_flight`)

### Providers (`[[fabric.providers]]`)

`ProviderKind` expands to three explicit variants:

1. `http`: OpenAI (`open_ai`), OpenAI Responses (`open_ai_responses`), or Anthropic (`anthropic`) HTTP provider (HTTPS only, `api_key_env` or `api_key_command`).
2. `codex_cli`: locked-down ChatGPT-subscription one-shot CLI backend (retained for headless tasks like Drep).
3. `external_managed`: non-proxied native CLI lane (e.g., `pi` Codex, Claude Code). Declares `model`, `max_active_sessions`, optional `quota_command` / `windows` / `on_stale`, and zero HTTP/credential fields. Admitted through `POST /v1/leases` with `mode = "native"` and skipped as `incompatible` on direct proxy inference endpoints.

Shared provider controls:

- `max_in_flight` (HTTP / `codex_cli`), `max_active_sessions` (optional; defaults to `max_in_flight` for proxied providers, required or default `1` for `external_managed`)
- `queue_timeout_ms` (default `0`), `max_queue_depth` (default `64`)
- Quota configuration:
  - `quota_command`: optional bounded argv (same validation & sandboxed `ProcessGroup` + `ChildEnvironment` execution as `api_key_command`, 5s timeout, 16 KiB stdout cap) emitting JSON `{ "windows": [{ "name": "weekly", "used_pct": 42.5, "resets_at": "2026-12-06T00:00:00Z" }] }`
  - `quota_poll_interval_s`: default `300` (`10..=86400`)
  - `quota_stale_after_s`: default `1800` (`30..=604800`)
  - `on_stale`: `"fail_open"` (default; marks readiness `degraded` + metric) | `"fail_closed"` (refuses new admissions when stale)
  - `[[fabric.providers.windows]]`:
    - `name`: window name (e.g. `"5h"`, `"weekly"`)
    - `admit_cap_pct`: `0.0..=100.0` (gates new leases & stateless admissions)
    - `hard_cap_pct`: optional `admit_cap_pct..=100.0` (defaults to `admit_cap_pct`; gates turns on already-pinned sessions)
    - `squeeze`: optional list of `{ before_reset_hours, admit_cap_pct, hard_cap_pct? }` steps; the tightest matching `before_reset_hours >= remaining_hours` step applies automatically

### Virtual routes (`[[routing.routes]]`)

- `model`: validated route name (`auto` reserved for `routing.default_model`)
- `privacy`: `local_only | cloud_allowed | cloud_only`
- `tiers`: ordered list of `[[routing.routes.tiers]]` (every local tier must precede every provider tier; targets unique across the whole route):
  - `strategy`: `"ordered"` (default) | `"most_headroom"` | `"soonest_reset_headroom"` | `"least_lanes"`
  - `targets`: non-empty list of `pool:<name>` or `provider:<name>`
- `pin_policy`: `"strict"` (default) | `"same_model_replica"` | `"allow_context_escalation"`
- `require_lease`: boolean (default `false`)
- `priority`: `"low" | "normal"` (default) | `"high"`
- `queue_timeout_ms`: optional route-level override on per-target queue waiting
- `default_reasoning_effort`: `low | medium | high | xhigh`
- `fallback_on`: closed set `{ busy, unhealthy, context_overflow, incompatible, rate_limited, precommit_failure, budget_exhausted, unauthenticated }` (default excludes `unauthenticated`; `budget_exhausted` is in the default set for turn-1/lease selection so capped providers cleanly fall forward to the next eligible plan)

## SQLite WAL state schema

Stored in a single embedded SQLite database (`PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000;`):

- `leases`:
  `lease_id TEXT PRIMARY KEY`, `client_name TEXT NOT NULL`, `route TEXT NOT NULL`,
  `mode TEXT NOT NULL`, `target_kind TEXT NOT NULL`, `target_name TEXT NOT NULL`,
  `member_name TEXT`, `model TEXT NOT NULL`, `model_revision TEXT`,
  `privacy TEXT NOT NULL`, `job_id TEXT`, `created_at INTEGER NOT NULL`,
  `last_activity_at INTEGER NOT NULL`, `expires_at INTEGER NOT NULL`,
  `released_at INTEGER`, `outcome TEXT`
- `quota_snapshots`:
  `provider TEXT NOT NULL`, `window_name TEXT NOT NULL`, `used_pct REAL NOT NULL`,
  `resets_at INTEGER`, `observed_at INTEGER NOT NULL`, `source TEXT NOT NULL`,
  `PRIMARY KEY (provider, window_name)`
- `cooldowns`:
  `target_key TEXT PRIMARY KEY`, `until_ts INTEGER NOT NULL`,
  `reason TEXT NOT NULL`, `consecutive_429 INTEGER NOT NULL`,
  `updated_at INTEGER NOT NULL`
- `overrides`:
  `provider TEXT PRIMARY KEY`, `drained INTEGER NOT NULL`,
  `admit_cap_pct REAL`, `hard_cap_pct REAL`, `expires_at INTEGER NOT NULL`,
  `reason TEXT NOT NULL`, `updated_at INTEGER NOT NULL`
- `usage_events`:
  `id INTEGER PRIMARY KEY AUTOINCREMENT`, `ts INTEGER NOT NULL`,
  `client_name TEXT NOT NULL`, `route TEXT NOT NULL`, `lease_id TEXT`,
  `job_id TEXT`, `target_kind TEXT NOT NULL`, `target_name TEXT NOT NULL`,
  `member_name TEXT`, `model TEXT NOT NULL`, `protocol TEXT NOT NULL`,
  `status_code INTEGER NOT NULL`, `input_tokens INTEGER NOT NULL`,
  `output_tokens INTEGER NOT NULL`, `cache_read_tokens INTEGER NOT NULL`,
  `cache_write_tokens INTEGER NOT NULL`, `duration_ms INTEGER NOT NULL`

All timestamps are UTC Unix epoch seconds (`INTEGER`) rendered as strict RFC 3339
UTC strings (`YYYY-MM-DDTHH:MM:SSZ`) at the HTTP/CLI boundary.

## HTTP control plane & CLI contracts

### Control-plane endpoints

- `POST /v1/leases` (`orchestrator`+): acquire a pinned lane lease (`route`, optional `privacy`, `exclude_targets`, `job_id`, `ttl_s`, `protocol`). Returns `201 Created` with `{ lease_id, mode, route, target, member, model, protocol, expires_at }`.
- `GET /v1/leases` (`orchestrator`+): list active leases.
- `GET /v1/leases/{id}` (`orchestrator`+): inspect one lease + its aggregated token usage.
- `POST /v1/leases/{id}/heartbeat` (`orchestrator`+): extend TTL.
- `DELETE /v1/leases/{id}` (`orchestrator`+): release lease (optional JSON body `{ outcome?, usage?: { input_tokens, output_tokens, cache_read_tokens, cache_write_tokens } }` for `external_managed` lanes).
- `GET /v1/budget` (`orchestrator`+): unified live view of every pool, resource group, and provider (readiness, active sessions, `max_active_sessions`, in-flight, cooldown `until`, per-window `used_pct` / effective `admit_cap_pct` / `hard_cap_pct` / `resets_at` / `stale`, active TTL override).
- `PUT /v1/providers/{name}/quota` (`orchestrator`+): push quota windows (`{ windows: [{ name, used_pct, resets_at? }], source? }`).
- `PUT /v1/providers/{name}/override` (`admin`): set TTL-bounded runtime override (`{ drained?, admit_cap_pct?, hard_cap_pct?, ttl_s | until_reset?, reason? }`).
- `DELETE /v1/providers/{name}/override` (`admin`): clear runtime override.
- `GET /v1/usage` (`orchestrator`+): aggregated SQLite usage ledger filtered by optional `client`, `job_id`, `lease_id`, `target`, `since`.
- `POST /v1/admin/reload` (`admin`): validate & atomically reload config file + `.env` (also triggered by `SIGHUP` on Unix).

### Thin CLI subcommands

All client subcommands target `--url` (default derived from `--config` `server.host`/`server.port`, or `OCTOROUTE_URL`), authenticate via `--api-key-env` (default `OCTOROUTE_ADMIN_KEY` / `OCTOROUTE_ORCHESTRATOR_KEY` / first matching configured client), and accept `--json`:

- `octoroute budget [--json]`
- `octoroute lease acquire --route <name> [--privacy local-only] [--exclude <target>]... [--job <id>] [--ttl <sec>] [--json]`
- `octoroute lease heartbeat <lease_id> [--ttl <sec>] [--json]`
- `octoroute lease release <lease_id> [--outcome <str>] [--input-tokens N] [--output-tokens N] [--json]`
- `octoroute lease list [--json]`
- `octoroute quota push <provider> --window <name> --used-pct <pct> [--resets-at <rfc3339>] [--json]`
- `octoroute override set <provider> [--drain] [--admit-cap <pct>] [--hard-cap <pct>] [--ttl <sec>] [--reason <text>] [--json]`
- `octoroute override clear <provider> [--json]`
- `octoroute reload [--json]`
- `octoroute usage [--client <name>] [--job <id>] [--lease <id>] [--target <name>] [--since <rfc3339>] [--json]`

## Response headers & bounded metrics

Retains all v3 gateway headers and adds:

- `X-Octoroute-Session` (when a request ran under a pinned session/lease)
- `X-Octoroute-Reset-At` (on budget/cooldown rejections when a reset/cooldown timestamp is known)

Bounded Prometheus families retain every v3 family (updated to `config_version="4"`) and add:

- `octoroute_fabric_provider_quota_used_pct{provider,window}` (gauge)
- `octoroute_fabric_provider_quota_cap_pct{provider,window}` (gauge)
- `octoroute_fabric_provider_quota_stale{provider}` (gauge)
- `octoroute_fabric_provider_cooldown_active{provider}` (gauge)
- `octoroute_fabric_target_active_sessions{target}` (gauge)
- `octoroute_fabric_tokens_total{target,kind}` (counter; `kind` in `input|output|cache_read|cache_write`)

## Implementation slices

1. **Slice 1 — Foundation:** `rusqlite` (bundled), RFC 3339 + CIDR helpers, SQLite WAL `StateStore`, scoped `ClientAuthenticator` + per-client RPM, `config_version = 4` schema & validation, live reload (`SIGHUP` + `/v1/admin/reload`).
2. **Slice 2 — Homelab & Queueing:** Dedicated local HTTP client with connect-time CIDR DNS guard + optional `local_ca_cert_path`, local `probe_mode` (`llama_cpp`, `strata`, `omlx`, `openai_compatible`) + conservative context estimation, `resource_groups` with loaded-model affinity, bounded priority queueing.
3. **Slice 3 — Quotas & Budget:** Reactive 429 cooldowns (`Retry-After` / `x-ratelimit-reset-*`), sandboxed `quota_command` poller, `PUT /v1/providers/{name}/quota`, hysteresis & reset-window squeeze math, TTL-bounded overrides, `GET /v1/budget`.
4. **Slice 4 — Sessions, Leases & Tiered Routing:** Explicit `/v1/leases` API, `X-Octoroute-Session` implicit pinning, `external_managed` targets, `exclude_targets`, strict/opt-in mid-session `pin_policy`, tiered routing strategies (`ordered`, `most_headroom`, `soonest_reset_headroom`, `least_lanes`).
5. **Slice 5 — Protocols, Usage & CLI:** Native `POST /v1/messages` & `POST /v1/responses` passthrough, OpenAI->Anthropic allowlist fixes, stream-tapped SQLite usage ledger (`GET /v1/usage`), thin CLI client subcommands, docs/AGENTS.md/quality-gate sweep.
