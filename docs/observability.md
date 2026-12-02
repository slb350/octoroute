# Observability

Octoroute v4 exposes bounded logs, request/response identity headers, SQLite
token usage aggregates, unified budget snapshots, readiness, and Prometheus
metrics without ever logging prompt or completion text.

## Logs

`observability.log_level` accepts `trace`, `debug`, `info`, `warn`, or `error`.
The runtime logs startup/shutdown, atomic config reloads, bounded route
identities, session IDs, admission states, pre-commit failures, and committed
statuses.

Prompts, responses, credentials, credential-command output, quota-command
output, and arbitrary provider errors are never log fields.

## Correlation headers

`X-Octoroute-Request-Id` is generated for every request and is the primary log
join key. `X-Request-Id` carries the same gateway ID: the transport's response
header allowlist drops an upstream `x-request-id`, so an upstream cannot claim
the gateway's correlation ID. Upstream identifiers remain available through the
allowlisted `x-generation-id` and `openai-request-id` headers.

Successful routed responses also identify the configured route, target,
pool/member or provider, optional pinned `X-Octoroute-Session`, and model
revision. Budget and 429 cooldown rejections attach `X-Octoroute-Reset-At` and
`Retry-After`.

## Metrics

`GET /metrics` requires an `admin` bearer credential and exposes
fixed-cardinality v4 gauges, counters, and histograms:

```text
octoroute_fabric_runtime_info{config_version="4",provider_runtime="complete"} 1
octoroute_fabric_pool_enabled{pool="workers"} 1
octoroute_fabric_provider_enabled{provider="openrouter"} 1
octoroute_fabric_provider_admissions_total{provider="openrouter",state="admitted"} 0
octoroute_fabric_provider_responses_total{provider="openrouter",outcome="success"} 0
octoroute_fabric_provider_fallbacks_total{provider="openrouter",trigger="rate_limited"} 0
octoroute_fabric_provider_probes_total{provider="openrouter",state="ready"} 0
octoroute_fabric_pool_admissions_total{pool="workers",state="admitted"} 0
octoroute_fabric_pool_fallbacks_total{pool="workers",trigger="busy"} 0
octoroute_fabric_routing_duration_seconds_bucket{le="0.05"} 0
octoroute_fabric_unknown_upstream_types_total{adapter="anthropic"} 0
octoroute_fabric_unknown_upstream_types_total{adapter="codex"} 0
octoroute_fabric_tokens_total{target="provider:openrouter",kind="input"} 0
octoroute_fabric_provider_quota_used_pct{provider="kimi",window="weekly"} 0
octoroute_fabric_provider_quota_cap_pct{provider="kimi",window="weekly"} 65
octoroute_fabric_provider_quota_stale{provider="kimi"} 0
octoroute_fabric_provider_cooldown_active{provider="kimi"} 0
octoroute_fabric_target_active_sessions{target="pool:workers"} 0
```

`octoroute_fabric_pool_fallbacks_total` signals that local capacity is spilling
to cloud. `octoroute_fabric_routing_duration_seconds` measures admission work
for one route step, excluding its upstream call.
`octoroute_fabric_unknown_upstream_types_total` counts skipped upstream content
blocks, events, and deltas. `octoroute_fabric_tokens_total` accumulates stream-tapped and lease-reported
`input`, `output`, `cache_read`, and `cache_write` token counts per validated
target. Counters and routing histogram buckets stay monotonic across atomic
configuration reloads (`SIGHUP` / `POST /v1/admin/reload`). The quota, cooldown,
and active session gauges are rendered directly from the embedded SQLite WAL
state store (`octoroute_fabric_provider_cooldown_active` clears immediately
when an admin runs `DELETE /v1/providers/{name}/cooldown` or `octoroute
cooldown clear <provider>`).

Labels come strictly from validated configuration names and closed enums.
Session IDs, job IDs, prompts, credentials, and raw provider errors never become
Prometheus labels.

## Budget & usage ledger

- `GET /v1/budget` (`orchestrator`+) returns the live capacity, lane, quota
  window, squeeze cap, cooldown, override, and warm loaded-model view (also
  queried via `octoroute budget`, pretty JSON by default or compact with
  `--json`).
- `GET /v1/usage` (`orchestrator`+) aggregates persisted token counts,
  `requests`, `error_requests`, and latencies from SQLite filtered by `client`,
  `route`, `job_id`, `lease_id`, `target`, `since`, and `until` (also queried
  via `octoroute usage`).

## Liveness and readiness

`GET /health/live` confirms the process is serving the v4 runtime
(`{"status":"ok","config_version":4}`).

`/health/ready` and `/health` are unauthenticated for orchestrator probes and
return `ready`, `degraded`, or `not_ready`. `degraded` triggers when at least
one target is ready while another is unavailable/unauthenticated OR when any
configured provider quota window is missing/stale. The per-pool and per-provider
breakdown is returned only to `orchestrator`+ callers, and the full snapshot is
cached for five seconds.

## Streaming failures

The first upstream body chunk is buffered before commitment. Failures before
that boundary obey `fallback_on`; errors after commitment remain stream errors
and never switch targets mid-response.
