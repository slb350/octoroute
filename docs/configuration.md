# Configuration

Octoroute accepts only `config_version = 4`. The parser denies unknown fields,
invalid cross-references, mixed privacy targets, and cloud-before-local tier
order before binding the listener or applying a live reload (`SIGHUP` or
`POST /v1/admin/reload`). Parse errors report a location without echoing raw
source values.

The canonical template is [`config.toml`](../config.toml); workstation loopback
defaults live in [`config.laptop.toml`](../config.laptop.toml).

## Server and scoped clients

```toml
config_version = 4

[server]
host = "127.0.0.1"
port = 8081
max_request_bytes = 8388608
request_body_timeout_ms = 30000
max_header_bytes = 32768
max_in_flight = 64
requests_per_minute = 120
state_db = "octoroute-state.sqlite"
usage_retention_days = 30
default_lease_ttl_s = 1800
trusted_local_cidrs = ["100.64.0.0/10"] # optional Tailscale/WireGuard CGNAT
# local_ca_cert_path = "/etc/octoroute/homelab-ca.pem"

[[server.clients]]
name = "worker"
api_key_env = "OCTOROUTE_WORKER_API_KEY"
role = "inference"              # inference | orchestrator | admin
allowed_routes = ["auto-route", "local"]
# privacy = "local_only"        # optional forced local-only disclosure
# requests_per_minute = 60      # defaults to server.requests_per_minute

[[server.clients]]
name = "operator"
api_key_env = "OCTOROUTE_API_KEY"
role = "admin"
```

Every client key lives in the environment or optional `.env` beside
`config.toml` (never inline in TOML). `state_db` accepts a file path (WAL mode)
or `":memory:"` for ephemeral runs. `usage_retention_days` prunes both
`usage_events` and inactive (released or expired) `leases` rows in bounded
batches.

## Shared hardware resource groups

Co-located local pools sharing one GPU or unified-memory host join a resource
group to coordinate concurrency, active lanes, and warm loaded-model affinity:

```toml
[[fabric.resource_groups]]
name = "studio-gpu"
max_in_flight = 1
max_active_sessions = 2
max_queue_depth = 32
prefer_loaded_model = true
```

## Local pools

```toml
[[fabric.local_pools]]
name = "workers"
enabled = true
probe_mode = "llama_cpp"        # llama_cpp | strata | omlx | openai_compatible
# health_path = "health"
# status_path = "v1/status"     # default for strata/omlx
context_admission = "exact"     # exact (llama_cpp only) | estimate | skip
model = "coding-worker-model"
model_revision = "immutable-release-id"
context_window = 131072
context_safety_tokens = 2048
default_max_output_tokens = 16384
timeout_ms = 1800000
token_count_timeout_ms = 15000
# first_byte_timeout_ms = 30000
queue_timeout_ms = 0            # 0 = fail-fast; >0 = priority-queued wait
max_queue_depth = 64
capabilities = ["chat", "stream", "tools", "structured_output", "reasoning"] # add "messages" for native /v1/messages
default_reasoning_effort = "medium"

[[fabric.local_pools.members]]
name = "worker-0"
base_url = "http://192.168.1.20:8000"
# resource_group = "studio-gpu"
# api_key_env = "LOCAL_MEMBER_KEY"
max_in_flight = 1
max_active_sessions = 2
priority = 100
```

Pools must declare at least `"chat"` or `"messages"` in `capabilities`:
`"messages"` enables native `POST /v1/messages` routing directly to the pool's
`/v1/messages` endpoint (supplying `default_max_output_tokens` when `max_tokens`
is omitted). Per-member `max_active_sessions` is enforced atomically in SQLite
both for proxied requests and explicit `POST /v1/leases`. `strategy` is an
optional legacy no-op retained only for `config_version = 4` backward
compatibility.

Local member URLs may use HTTP or HTTPS (with optional
`server.local_ca_cert_path`) and may use hostnames (e.g. `https://ai-1.ts.net`),
because Octoroute's dedicated local HTTP client validates every resolved IP
address at connect time against loopback, RFC 1918, link-local, IPv6 ULA, and
`server.trusted_local_cidrs`.

## Providers

### HTTP providers (`open_ai`, `open_ai_responses`, `anthropic`)

```toml
[[fabric.providers]]
name = "kimi"
enabled = true
kind = "http"
endpoint = "https://api.kimi.com/coding/v1"
protocol = "anthropic"          # open_ai | open_ai_responses | anthropic
model = "k3"
api_key_env = "KIMI_API_KEY"    # or api_key_command = ["secret-tool", ...]
max_in_flight = 2
max_active_sessions = 2
queue_timeout_ms = 0
max_queue_depth = 64
max_tokens = 200000
timeout_ms = 1800000
readiness_ttl_ms = 30000
readiness_timeout_ms = 30000
# reasoning_effort = "high"
# temperature = 0.2
# profile = "open_router_auto"  # open_ai only; or "opencode_go" for OpenCode Go HTTP providers
# cost_tier = "low"             # open_router_auto only: low | medium | high | max (default "low"; OpenRouter routes max as high)

# Optional quota poller & hysteresis/squeeze windows
# quota_command = ["/usr/local/bin/check-kimi-quota"]
quota_poll_interval_s = 300
quota_stale_after_s = 1200
on_stale = "fail_open"          # fail_open | fail_closed

[[fabric.providers.windows]]
name = "weekly"
admit_cap_pct = 65.0            # stop NEW leases/stateless work at 65%
hard_cap_pct = 75.0             # stop active pinned turns at 75%
squeeze = [
  { before_reset_hours = 12.0, admit_cap_pct = 85.0, hard_cap_pct = 92.0 },
  { before_reset_hours = 4.0, admit_cap_pct = 95.0, hard_cap_pct = 98.0 },
]
```

Setting `profile = "open_router_auto"` enforces the server-owned Auto Router
plugin policy with optional `cost_tier` (`low` | `medium` | `high` | `max`,
defaulting to `"low"`; OpenRouter's Auto Router guide documents `low`,
`medium`, and `high` and says it still accepts `max` but routes it as `high`,
although its API reference still lists `max` as the `[80, 100]` cost band, so
do not rely on `max` buying more than `high`). The policy is written under the
plugin id the configured `model` reads: `openrouter/auto-beta` answers only to
`auto-beta-router`, while `openrouter/auto` and `openrouter/auto-code` (and
any other model) answer to `auto-router` - OpenRouter documents that settings
under another slug's plugin id are accepted but silently ignored, so writing
`auto-router` for the beta slug would silently leave the request on the
default, more expensive policy. Client-controlled steering fields
(`allowed_models`, `excluded_models`, `cost_quality_tradeoff`, `enabled`,
`pin_model`) are stripped from that entry, and a client `cost_tier`, `models`,
`allowed_models`, or `excluded_models` on a `jev-router`/`decisions-router`
entry is removed as well, because OpenRouter documents that `cost_tier` takes
precedence over the `auto-router` entry's cost tier and replaces the shared
routing policy with that tier, and that the model lists narrow the router's
candidates like the steering fields above. Other client plugin fields are
preserved. Setting `cost_tier` on any other profile or provider
kind fails validation. Setting `profile = "opencode_go"` on an HTTP provider
requires a validated per-conversation session ID (`X-Octoroute-Session` or
fallback `x-opencode-session`) before taking a permit or resolving credentials,
fails closed as `incompatible` when no session ID is present (so multi-step
routes with `"incompatible"` in `fallback_on` fall forward cleanly), and
forwards that ID upstream in `x-opencode-session`. On `open_ai_responses`
providers, configured `reasoning_effort`, `temperature`, and `max_tokens`
defaults map to `reasoning.effort`, `temperature`, and `max_output_tokens` when
omitted by the caller. All pooled cloud HTTP requests and readiness probes send
`User-Agent: octoroute/<version>`.

### Codex CLI (`kind = "codex_cli"`)

One-shot sandboxed ChatGPT-subscription runner for headless jobs (such as Drep):

```toml
[[fabric.providers]]
name = "codex"
kind = "codex_cli"
model = "gpt-5.6-sol"
executable = "codex"
max_in_flight = 1
max_active_sessions = 1
timeout_ms = 1800000
reasoning_effort = "xhigh"
```

### External-managed native CLIs (`kind = "external_managed"`)

Tracks native harnesses (`pi` Codex, Claude Code) in the same SQLite lane table,
quota windows, squeeze schedules, and usage ledger without proxying their wire
traffic:

```toml
[[fabric.providers]]
name = "codex-native"
kind = "external_managed"
model = "gpt-5.6-sol"
max_active_sessions = 3
```

## Tiered virtual routes

```toml
[routing]
default_model = "auto-route"

[[routing.routes]]
model = "auto-route"
privacy = "cloud_allowed"       # local_only | cloud_allowed | cloud_only
pin_policy = "strict"           # strict | same_model_replica | allow_context_escalation
require_lease = false
priority = "normal"             # high | normal | low
# queue_timeout_ms = 5000       # optional route-level queue wait override
default_reasoning_effort = "medium"
fallback_on = [
  "busy", "unhealthy", "context_overflow", "incompatible",
  "rate_limited", "precommit_failure", "budget_exhausted"
]

[[routing.routes.tiers]]
strategy = "ordered"            # ordered | most_headroom | soonest_reset_headroom | least_lanes
targets = ["pool:workers"]

[[routing.routes.tiers]]
strategy = "most_headroom"
targets = ["provider:kimi", "provider:zai"]
```

All local tiers must precede all provider tiers, and no target may repeat across
tiers in the same route. `unauthenticated` remains outside the default
`fallback_on` set so dead credentials surface immediately instead of silently
redirecting spend.

## Observability

```toml
[observability]
log_level = "info"              # trace | debug | info | warn | error
```
