# Architecture

Octoroute v4 separates a stable client & orchestrator contract from physical
homelab and cloud inference targets, backed by an embedded SQLite WAL state
store and atomic configuration reload.

```text
Inference clients (/v1/chat/completions, /v1/messages, /v1/responses)
Orchestrators & CLI (/v1/leases*, /v1/budget, /v1/usage, /v1/providers/*/quota)
Operators (/v1/providers/*/override|cooldown, /v1/admin/reload, SIGHUP, /metrics)
          |
   scoped static auth + per-client RPM + inbound permit
          |
   virtual route + privacy + exclusion directives + pinned lease lookup
          |
   ordered tier planner (ordered | most_headroom | soonest_reset_headroom | least_lanes)
      /               |                \
local pools      provider registry     external_managed lanes
(llama.cpp,      (OpenAI, Responses,   (native CLIs tracked in
 Strata, oMLX,    Anthropic native &    SQLite leases, quotas,
 resource_groups) translated, Codex)    and release usage)
```

## Static configuration boundary & live reload

`FabricConfig` validates the complete `config_version = 4` document before
binding the listener or applying an atomic reload (`SIGHUP` or
`POST /v1/admin/reload`):

- stable names, scoped `[[server.clients]]`, and cross-references;
- local tiers strictly before provider tiers;
- reserved `auto` alias and non-repeating route targets;
- route privacy versus target kinds and client `force_local_only`;
- URL, model, environment-name, credential-argv, quota-window/squeeze,
  context, concurrency, queue, and timeout bounds;
- exactly one credential source for each HTTP provider;
- provider-kind-specific fields (`http`, `codex_cli`, `external_managed`).

The parser denies unknown fields and omits raw source values from errors.
Atomic reload builds a fresh `LiveRuntime` and swaps it under an `RwLock` while
preserving active SQLite leases, quotas, cooldowns, overrides, usage rows, and
in-flight streams. Reload continuity also keeps monotonic `FabricMetrics`
counters and routing histograms, carries warm `loaded_model` state across
reloads for `resource_groups` with `prefer_loaded_model = true`, and attaches
the live local HTTP `Client` directly to each `PoolLease` so in-flight local
requests remain unaffected by runtime swaps.

## Persistent SQLite state (`state/`)

One embedded SQLite database in WAL mode (`server.state_db`, default
`octoroute-state.sqlite`, or `:memory:` for tests) persists:

- `leases`: explicit (`POST /v1/leases`, with optional `protocol` and `mode`)
  and implicit (`X-Octoroute-Session` or fallback `x-opencode-session`) pinned
  lanes with atomic per-target, per-member (`max_active_sessions`), and
  per-resource-group concurrency checks; inactive (released or expired) rows
  older than `server.usage_retention_days` are pruned in bounded batches;
- `quota_snapshots`: multi-window observed subscription usage (`used_pct`,
  `resets_at`, `source`, `observed_at`) from `quota.command` pollers or
  `PUT /v1/providers/{name}/quota`;
- `cooldowns`: reactive 429 cooldown windows (`Retry-After` /
  `x-ratelimit-reset-*` or bounded exponential backoff), clearable early by an
  admin via `DELETE /v1/providers/{name}/cooldown`;
- `overrides`: TTL-bounded or `until_reset` admin drain/cap overrides;
- `usage_events`: passive stream-tapped and lease-reported token totals
  (never prompts or completion text), queried with `route`/`until` filters and
  `error_requests` counts, and pruned by `server.usage_retention_days`.

## Request boundary & multi-protocol data plane

`GatewayRequest` retains the parsed JSON object across three protocols:

- `POST /v1/chat/completions`: OpenAI Chat Completions to local pools, OpenAI
  HTTP, Anthropic (translated, including `parallel_tool_calls` and
  `response_format: json_schema`), or Codex CLI;
- `POST /v1/messages`: native Anthropic Messages passthrough (accepts
  `Authorization: Bearer` or `x-api-key`, preserves `cache_control` and
  `thinking`, validates and forwards `anthropic-beta`, patches `model` and
  default `max_tokens`) to `protocol = "anthropic"` providers or local pools
  declaring `"messages"` capability;
- `POST /v1/responses`: native OpenAI Responses passthrough (patches `model` and
  applies configured provider defaults when omitted).

Virtual routing is deterministic. Octoroute never classifies prompt text to
choose a model or role; clients name a route and optional headers
(`X-Octoroute-Privacy`, `X-Octoroute-Session`, `X-Octoroute-Job`,
`X-Octoroute-Exclude-Targets` / `X-Octoroute-Exclude`, `anthropic-beta`).

## Local pool runtime & shared resource groups

Each `LlamaCppPool` owns equivalent local members sharing a dedicated local
pooled HTTP client (`LocalDnsResolver` enforces private/loopback/link-local/ULA
and configured `server.trusted_local_cidrs` at connect time, plus optional
`server.local_ca_cert_path`).

Local pools support four probe modes (`llama_cpp`, `strata`, `omlx`,
`openai_compatible`) and three context admission modes (`exact`, `estimate`,
`skip`). Members may join a shared `[[fabric.resource_groups]]` entry so
co-located pools on one homelab GPU/UMA box share `max_in_flight`,
`max_active_sessions`, and loaded-model affinity (`prefer_loaded_model`).

Both local members and providers use a cancellation-safe `PrioritySemaphore`
(`high > normal > low`) with optional bounded waiting (`queue_timeout_ms`,
`max_queue_depth`; default `0` = fail-fast).

## Provider registry, quotas, and pinning

`ProviderRegistry` manages three explicit variants (`Http`, `CodexCli`,
`ExternalManaged`). Credentials remain lazy and isolated per request.

Before provider admission, `evaluate_provider_budget` combines configured
windows, declarative squeeze steps (`before_reset_hours`), active SQLite
overrides, and active 429 cooldowns:

- new admissions check `admit_cap_pct` (and `on_stale = "fail_closed"` if set);
- active pinned sessions check `hard_cap_pct` (hysteresis lets in-flight jobs
  finish cleanly while new work spills elsewhere);
- `pin_policy = "strict"` (default) guarantees Turns 2..N never silently switch
  provider/model; opt-in `same_model_replica` or `allow_context_escalation`
  relax this only when explicitly configured on a route.

## Commitment point & passive usage tap

Upstream headers and the first usable body chunk are buffered before commitment.
Once committed, permits stay attached to the response body stream and a passive
usage tap parses `usage` blocks from JSON or SSE `[DONE]` / `message_delta`
events in memory without retaining prompt or response text.
