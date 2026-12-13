# Security

Octoroute is an authenticated proxy and capacity-control plane across local and
external trust boundaries. Treat its configuration, service account, `.env`,
SQLite state database, and listening interface as security-sensitive.

## Scoped static authentication

Every inference, control-plane, and admin endpoint authenticates against
`[[server.clients]]` using constant-time secret comparison. Raw keys never
appear in TOML; each client names an `api_key_env` variable resolved from the
process environment or optional `.env` beside `config.toml`.

Roles follow a strict hierarchy (`admin > orchestrator > inference`):

- `inference` (e.g., worker harnesses): data-plane routes (`/v1/chat/completions`,
  `/v1/messages`, `/v1/responses`, `/v1/models`) filtered by optional
  `allowed_routes`, optional forced `privacy = "local_only"`, and per-client
  `requests_per_minute`. Cannot view budgets, manipulate leases, push quotas,
  read usage, reload config, or scrape `/metrics`.
- `orchestrator`: `inference` plus `/v1/leases*`, `/v1/budget`, `/v1/usage`,
  `/v1/providers/{name}/quota`, and authenticated `/health/ready` breakdowns.
- `admin`: `orchestrator` plus `/v1/providers/{name}/override`,
  `/v1/admin/reload`, and `/metrics`.

`/v1/messages` accepts either `Authorization: Bearer` or Anthropic-native
`x-api-key` (rejecting mismatched dual headers); all other authenticated routes
require `Authorization: Bearer`.

## Credential isolation

The inbound client secrets and enabled local-member secrets resolve at startup
and on reload. Cloud provider credentials remain lazy: building the registry,
listing models, and executing `local_only` traffic never resolve them.

An HTTP provider accepts exactly one of:

- `api_key_env`; or
- `api_key_command`, a literal argv without shell interpretation.

Both `api_key_command` and `quota.command` accept bounded argv without control
characters and run in an isolated process group (`ProcessGroup`) with a cleared
environment plus a narrow allowlist, null stdin/stderr, piped stdout, timeout,
kill-on-drop, and strict output size caps. Credentials are cached for five
minutes and discarded immediately on upstream 401, 403, or 407.

## Local-only disclosure & connect-time DNS/IP guard

Routes declared `local_only`, clients with `privacy = "local_only"`, and
requests carrying `X-Octoroute-Privacy: local-only` strip all provider tiers
before admission. Local-only requests never resolve provider credentials, run
provider commands, or contact external endpoints.

All local pool traffic runs over a dedicated pooled rustls HTTP client whose
`LocalDnsResolver` validates every resolved IP address at connect time against
loopback, RFC 1918 private space, link-local, IPv6 ULA, and explicitly
configured `server.trusted_local_cidrs` (for example `100.64.0.0/10` for
Tailscale). Hostnames (including homelab DNS names over HTTPS with optional
`server.local_ca_cert_path`) are permitted only when every resolved address
falls inside the trusted local boundary, blocking DNS rebinding to public IPs.

## Provider transport & provider profiles

External HTTP providers require absolute HTTPS endpoints without embedded
credentials, queries, or fragments, send `User-Agent: octoroute/<version>`, and
refuse upstream redirects so custom headers (`x-api-key`) can never cross
origins.

`profile = "open_router_auto"` enforces the server-owned Auto Router plugin
policy: it writes the entry under the plugin id the configured `model` reads
(`auto-beta-router` for `openrouter/auto-beta`, `auto-router` otherwise,
matching OpenRouter's per-slug plugin ids), strips client-controlled steering
fields (`allowed_models`, `excluded_models`, `cost_quality_tradeoff`, `enabled`,
`pin_model`), and removes a client `cost_tier`, `models`, `allowed_models`, and
`excluded_models` from `jev-router`/`decisions-router` entries, which
OpenRouter documents as overriding the shared routing policy, so a caller
cannot spend above the server's `cost_tier` or steer the router's candidates
through the alias.

`profile = "opencode_go"` requires a validated per-conversation session ID
(from `X-Octoroute-Session`, or fallback `x-opencode-session` when
`X-Octoroute-Session` is absent) before taking a permit or resolving
credentials, fails closed as `incompatible` when no session ID is present, and
forwards that bounded identifier upstream in `x-opencode-session` only for
`opencode_go` providers.

## Zero prompt logging & bounded state

Errors, structured logs, Prometheus labels, and SQLite tables omit:

- prompt text and message content;
- model completions and tool arguments/outputs;
- inbound and upstream credentials;
- credential-command and quota-command raw output;
- arbitrary upstream error bodies.

The SQLite `usage_events` table stores only timestamps, validated route/target/
client identifiers, optional bounded `lease_id`/`job_id`, HTTP status, latency,
and integer token counts, pruned automatically by `server.usage_retention_days`.

## Codex CLI isolation

The one-shot `codex_cli` adapter inherits only a narrow environment allowlist
(dropping `OCTOROUTE_*` and secret/token/auth variables), pins
`forced_login_method = "chatgpt"`, runs in a temporary empty directory with
`--sandbox read-only`, `--ephemeral`, `--ignore-user-config`, `-a never`, six
`--disable` flags, `project_doc_max_bytes=0`, process-group termination, and
bounded file-backed capture.

## Operational hardening

- Bind to `127.0.0.1` on workstations (`config.laptop.toml`) or front
  non-loopback listeners with TLS and network ACLs.
- Give worker processes only an `inference`-role key (never `admin` or
  upstream provider keys) so a leaked worker environment cannot access provider
  secrets or alter gateway quotas/overrides.
- Restrict permissions on `config.toml`, `.env`, and `octoroute-state.sqlite`.
- Restrict network access to `/health/ready` on trusted operator networks.
