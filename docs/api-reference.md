# API reference

Octoroute v4 exposes a multi-protocol inference data plane and a persistent
capacity/quota control plane. Unless noted otherwise, protected endpoints
require a scoped static credential from `[[server.clients]]`:

```http
Authorization: Bearer <CLIENT_API_KEY>
```

On `POST /v1/messages`, Anthropic-native `x-api-key: <CLIENT_API_KEY>` is also
accepted (if both headers are sent they must match).

## Data plane (`inference` role or higher)

### `POST /v1/chat/completions`

OpenAI Chat Completions endpoint routed across local pools (llama.cpp, Strata,
oMLX, generic OpenAI-compatible), OpenAI HTTP providers, Anthropic HTTP
providers (translated), and one-shot `codex_cli` providers.

### `POST /v1/messages`

Native Anthropic Messages passthrough. Preserves `system` blocks,
`cache_control`, `thinking`, and tool definitions verbatim, rewriting only
`model` (and supplying configured `max_tokens` when omitted) before forwarding
to `protocol = "anthropic"` providers.

### `POST /v1/responses`

Native OpenAI Responses passthrough. Rewrites `model` and forwards verbatim to
`protocol = "open_ai_responses"` providers.

### Request directives

All inference endpoints accept bounded control headers:

| Header | Purpose |
| --- | --- |
| `X-Octoroute-Privacy: local-only` | Strip all cloud provider tiers before admission (400 on `cloud_only` routes) |
| `X-Octoroute-Session: <id>` | Bind to an active lease from `POST /v1/leases`, or implicitly pin on Turn 1 |
| `x-opencode-session: <id>` | Fallback session ID when `X-Octoroute-Session` is absent (same 1..=128 bounded identifier rules); forwarded upstream on `profile = "opencode_go"` providers |
| `X-Octoroute-Job: <id>` | Tag passive SQLite token usage rows for per-job accounting |
| `X-Octoroute-Exclude-Targets: <csv>` | Exclude `pool:<name>`, `provider:<name>`, or `<provider>` (e.g. no-self-review) |
| `X-Octoroute-Exclude-Provider: <name>` | Shorthand single-provider exclusion |

### Local capability & context admission

Local `llama_cpp` pools reserve output tokens using `n_predict` first, then
`max_completion_tokens`, then `max_tokens` (or `default_max_output_tokens`), and
query `/v1/chat/completions/input_tokens` when `context_admission = "exact"`.
Strata, oMLX, and generic local pools default to `context_admission = "estimate"`
(conservative UTF-8 byte ratio) or `"skip"`. Negative `n_predict` is rejected
with `400` (`invalid_token_budget`) on local pools.

### Success response headers

| Header | Meaning |
| --- | --- |
| `X-Octoroute-Destination` | `local` or `cloud` |
| `X-Octoroute-Reason` | `local_pool` or `provider` |
| `X-Octoroute-Route` | Selected virtual route |
| `X-Octoroute-Target` | `pool:name` or `provider:name` |
| `X-Octoroute-Upstream` | Selected pool/member or provider |
| `X-Octoroute-Pool` | Local pool, when local |
| `X-Octoroute-Member` | Local member, when local |
| `X-Octoroute-Model-Revision` | Local model revision, when local |
| `X-Octoroute-Provider` | Provider name, when cloud |
| `X-Octoroute-Session` | Active pinned session/lease ID, when bound |
| `X-Octoroute-Reset-At` | RFC 3339 UTC reset/cooldown expiry on 429 budget or cooldown rejections |
| `X-Octoroute-Request-Id` | Gateway-generated UUID |
| `X-Request-Id` | Same gateway UUID (upstream `x-request-id` is never forwarded) |

### Errors

Errors use the OpenAI-compatible envelope (`{"error":{"message","type","code"}}`):

- `400`: invalid JSON, envelope, privacy/session/exclusion directive, route,
  token budget, `local_incompatible`, `local_context_overflow`, or attempting to
  proxy a `native` (`external_managed`) lease;
- `401`: missing or invalid client credential;
- `403`: insufficient client role or route outside `allowed_routes` (`route_not_allowed`);
- `408`: authenticated request body exceeded `server.request_body_timeout_ms`;
- `409`: `lease_required` (route sets `require_lease = true`), `duplicate_lease_id`,
  or `session_route_mismatch`;
- `413`: request body exceeded `server.max_request_bytes` (or 64 KiB on control routes);
- `429`: inbound per-client RPM or concurrency limit, `provider_budget_exhausted`,
  `provider_rate_limited`, or `no_budget_eligible_target` (with `Retry-After`
  and `X-Octoroute-Reset-At` when known);
- `431`: headers exceeded `server.max_header_bytes`;
- `502`: pre-commit upstream failure or upstream credential rejection
  (`local_credential_rejected`, `provider_credential_rejected`);
- `503`: no eligible target available (`busy`, `unhealthy`, `disabled`,
  `token_count_unavailable`, `unauthenticated`, `incompatible`).

### `GET /v1/models`

Authenticated (`inference`+). Returns `auto` plus every configured route
permitted by the caller's `allowed_routes`.

## Control plane (`orchestrator` role or higher)

### `POST /v1/leases`

Acquire a persistent pinned lane lease across proxied pools/providers and
`external_managed` native CLIs. Accepts `route`, optional `privacy`,
`exclude_targets`, `job_id`, `ttl_s` (10..86400), and `lease_id`. Returns `201`
with the persisted lease (`mode: "proxy" | "native"`, `target`, `member`,
`resource_group`, `model`, `expires_at`).

### `GET /v1/leases` and `GET /v1/leases/{id}`

List all active leases or inspect a specific lease including aggregated usage.

### `POST /v1/leases/{id}/heartbeat`

Extend an active lease's idle TTL (optional `{"ttl_s": ...}`).

### `DELETE /v1/leases/{id}`

Release a lease and optionally record final `outcome` and `usage`
(`input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens` —
used by `external_managed` harnesses such as `pi` Codex or Claude Code).

### `GET /v1/budget`

Unified live capacity & quota snapshot across `resource_groups` (in-flight,
active sessions, warm `loaded_model`), `pools`, and `providers` (effective
admit/hard caps after squeeze curves and overrides, headroom, staleness,
cooldown expiry, and `available_for_new_lease` / `available_for_pinned_turn`).

### `PUT /v1/providers/{name}/quota`

Push observed multi-window quota readings:

```json
{
  "windows": [
    {"name": "weekly", "used_pct": 52.0, "resets_at": "2026-12-06T00:00:00Z"}
  ]
}
```

### `GET /v1/usage`

Query passive and lease-reported token aggregates from SQLite with optional
query parameters `client`, `job_id`, `lease_id`, `target`, and RFC 3339 `since`.

## Admin plane (`admin` role)

### `PUT /v1/providers/{name}/override` and `DELETE /v1/providers/{name}/override`

Set or clear a persisted runtime override (`drained`, `admit_cap_pct`,
`hard_cap_pct`, `reason`) bounded by either `ttl_s` (1..604800) or
`until_reset = true`.

### `POST /v1/admin/reload`

Re-read and validate `config.toml` + optional `.env` and atomically swap the
live runtime while preserving active SQLite state and in-flight streams.

### `GET /metrics`

Admin-authenticated Prometheus text exposition
(`text/plain; version=0.0.4; charset=utf-8`) with bounded label families:

- `octoroute_fabric_runtime_info{config_version,provider_runtime}` gauge;
- `octoroute_fabric_pool_enabled{pool}` and
  `octoroute_fabric_provider_enabled{provider}` gauges;
- `octoroute_fabric_pool_admissions_total{pool,state}`;
- `octoroute_fabric_pool_fallbacks_total{pool,trigger}`;
- `octoroute_fabric_provider_admissions_total{provider,state}`;
- `octoroute_fabric_provider_responses_total{provider,outcome}`;
- `octoroute_fabric_provider_fallbacks_total{provider,trigger}`;
- `octoroute_fabric_provider_probes_total{provider,state}`;
- `octoroute_fabric_routing_duration_seconds` histogram;
- `octoroute_fabric_unknown_upstream_types_total{adapter}`;
- `octoroute_fabric_tokens_total{target,kind}`;
- `octoroute_fabric_provider_quota_used_pct{provider,window}` and
  `octoroute_fabric_provider_quota_cap_pct{provider,window}` gauges;
- `octoroute_fabric_provider_quota_stale{provider}` gauge;
- `octoroute_fabric_provider_cooldown_active{provider}` gauge;
- `octoroute_fabric_target_active_sessions{target}` gauge.

## Health (unauthenticated)

### `GET /health/live`

Returns `{"status":"ok","config_version":4}`.

### `GET /health/ready` and `GET /health`

Returns `200` when at least one reachable pool or provider is `ready`, else
`503`. Aggregate `status` is `ready`, `degraded` (at least one target is
unhealthy/unauthenticated or any configured provider quota window is stale), or
`not_ready`. The per-pool and per-provider breakdown is included only for
`orchestrator`+ callers, and the full snapshot is cached for 5 seconds.

## CLI subcommands

The `octoroute` binary ships thin HTTP client subcommands targeting a running
daemon without placing bearer secrets in argv.

### Global flags & resolution

| Flag | Purpose |
| --- | --- |
| `-c, --config <PATH>` | Path to the v4 config file (default `config.toml`); also locates optional sibling `.env` |
| `--url <URL>` | Daemon base URL (order: `--url`, `OCTOROUTE_URL`, `server.host:port` from `--config`, `http://127.0.0.1:8081/`) |
| `--api-key-env <VAR>` | Environment variable holding the bearer token (default order: `OCTOROUTE_ADMIN_KEY`, `OCTOROUTE_ORCHESTRATOR_KEY`, `OCTOROUTE_API_KEY`, then configured `[[server.clients]]` keys from process env and sibling `.env`) |
| `--json` | Emit compact raw JSON instead of pretty-printed JSON |

### Subcommands

- `octoroute config [-o, --output <PATH>]` — emit the v4 configuration template
  to stdout or a new file (refuses to overwrite an existing file).
- `octoroute budget` — `GET /v1/budget` (`orchestrator`+).
- `octoroute lease acquire --route <NAME> [--privacy <local-only|cloud-allowed|cloud-only>] [--exclude <TARGET>]... [--job <ID>] [--ttl <SECS>] [--lease-id <ID>]` — `POST /v1/leases` (`orchestrator`+).
- `octoroute lease heartbeat <LEASE_ID> [--ttl <SECS>]` — `POST /v1/leases/{id}/heartbeat` (`orchestrator`+).
- `octoroute lease release <LEASE_ID> [--outcome <STR>] [--input-tokens <N>] [--output-tokens <N>] [--cache-read-tokens <N>] [--cache-write-tokens <N>]` — `DELETE /v1/leases/{id}` (`orchestrator`+).
- `octoroute lease list` — `GET /v1/leases` (`orchestrator`+).
- `octoroute lease get <LEASE_ID>` — `GET /v1/leases/{id}` (`orchestrator`+).
- `octoroute quota push <PROVIDER> --window <NAME> --used-pct <PCT> [--resets-at <RFC3339>] [--source <STR>]` — `PUT /v1/providers/{name}/quota` (`orchestrator`+).
- `octoroute override set <PROVIDER> [--drain] [--admit-cap <PCT>] [--hard-cap <PCT>] [--ttl <SECS>] [--until-reset] [--reason <TEXT>]` — `PUT /v1/providers/{name}/override` (`admin`).
- `octoroute override clear <PROVIDER>` — `DELETE /v1/providers/{name}/override` (`admin`).
- `octoroute reload` — `POST /v1/admin/reload` (`admin`).
- `octoroute usage [--client <NAME>] [--job <ID>] [--lease <ID>] [--target <NAME>] [--since <RFC3339>]` — `GET /v1/usage` (`orchestrator`+).

## Security headers

Every route adds `nosniff`, frame denial, no-referrer, restrictive permissions
policy, and a deny-all content security policy, plus a gateway request ID.
