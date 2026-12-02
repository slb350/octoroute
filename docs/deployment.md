# Deployment

Octoroute v4 is a single Rust service backed by an embedded SQLite WAL state
database in front of local inference pools (`llama_cpp`, `strata`, `omlx`,
`openai_compatible`), cloud/subscription HTTP providers, one-shot `codex_cli`
workers, and `external_managed` native CLI lanes.

## Prepare configuration

Start from `config.toml` or `config.laptop.toml` (`config_version = 4`). Set:

- `server.state_db` pointing to a writable path owned by the service account
  (for example `/var/lib/octoroute/state.sqlite`; SQLite WAL creates
  `state.sqlite-wal` and `state.sqlite-shm` beside it);
- `server.trusted_local_cidrs` if local pool members resolve inside non-RFC1918
  private ranges such as Tailscale (`["100.64.0.0/10"]`), plus optional
  `server.local_ca_cert_path` for internal HTTPS local endpoints;
- scoped `[[server.clients]]` entries (`inference`, `orchestrator`, `admin`);
- local `[[fabric.resource_groups]]` and `[[fabric.local_pools]]` with explicit
  `probe_mode`, `context_admission`, immutable `model_revision`, and limits;
- `[[fabric.providers]]` with quota windows/squeeze rules and
  `[[routing.routes]]` with ordered `[[routing.routes.tiers]]`, `privacy`, and
  `pin_policy`.

Create a `.env` beside the selected config file:

```dotenv
OCTOROUTE_API_KEY=<long random admin/orchestrator secret>
OPENROUTER_API_KEY=<provider credential when used>
ZAI_API_KEY=<provider credential when used>
KIMI_API_KEY=<Anthropic-compatible provider credential when used>
```

Add separate `*_KEY` variables for lower-privilege `inference` or `orchestrator`
clients configured in `[[server.clients]]` so sandboxed workers cannot invoke
admin endpoints or bypass `allowed_routes` / `privacy = "local_only"`.

The process environment overrides `.env` (an exported-but-empty variable does
not shadow a `.env` value). Provider variables can be omitted at startup, but
the provider will remain unavailable when selected or probed. Configured
inbound client keys and credentials for enabled authenticated local members
must exist at startup.

Restrict both `config.toml` and `.env` to the service account (`0600`).

For an enabled `codex_cli` provider, install the official `codex` executable
for the service account and complete ChatGPT login under its `CODEX_HOME`.
The supplied systemd unit creates `/var/lib/octoroute` (for `state.sqlite`) and
`/var/lib/octoroute/codex` (for Codex login state); log in and verify the
diagnostic with the same identity and environment before startup:

```bash
sudo install -d -o octoroute -g octoroute -m 0700 /var/lib/octoroute /var/lib/octoroute/codex
sudo -u octoroute env CODEX_HOME=/var/lib/octoroute/codex codex login
sudo -u octoroute env CODEX_HOME=/var/lib/octoroute/codex codex doctor --json
```

## Build and run

Validate the configuration and environment bindings offline first, then start
the daemon:

```bash
cargo build --locked --release
target/release/octoroute check --config /opt/octoroute/config.toml
target/release/octoroute --config /opt/octoroute/config.toml
```

`octoroute check` runs static `config_version = 4` validation, checks
cross-references and CIDR rules, and verifies inbound client and enabled
local-member environment bindings from `.env` / process env without binding the
listener or touching `state_db`.

The repository includes example systemd units in `deploy/`.
[deploy/octoroute.service](../deploy/octoroute.service) sets
`StateDirectory=octoroute octoroute/codex` so `/var/lib/octoroute/` stays
writable for SQLite WAL files under `ProtectSystem=strict`, and wires
`ExecReload=/bin/kill -HUP $MAINPID` for atomic configuration reload. Adjust
user/group, paths, network dependencies, and local-model service relationships
for the host.

## Network placement

- Bind `127.0.0.1` for a same-host client.
- For remote clients, bind a private address and place authenticated TLS in
  front of Octoroute.
- Keep local pool members on trusted private networks. Octoroute's local client
  validates resolved IPs at connect time against loopback, RFC 1918,
  link-local, ULA, and `server.trusted_local_cidrs` so DNS rebinding to a
  public IP fails closed before any bytes are sent.
- Restrict outbound traffic to configured HTTPS provider endpoints at the
  network, not through proxy variables: Octoroute's own client sets
  `no_proxy`, so `HTTP_PROXY` and friends do not route its provider calls. The
  Codex child does inherit them.
- Do not expose local health, slot, status, or token-count endpoints publicly.
- Restrict Octoroute's unauthenticated readiness endpoint to operator networks:
  a cache refresh resolves provider credentials and can execute the bounded
  Codex diagnostic, though it sends no prompt body. Detailed per-pool and
  per-provider status requires an `orchestrator` or `admin` bearer token.

## Startup sequence

Startup performs static `config_version = 4` validation, loads the optional
`.env`, resolves configured inbound client secrets and enabled local-member
secrets, opens and migrates the SQLite WAL `state_db`, constructs local pools,
resource groups, and provider adapters without reading cloud provider
credentials or launching Codex, and starts background lease-expiry,
usage-pruning, and optional `quota_command` poller tasks.

The listener binds only after those steps succeed. Provider credentials and
Codex availability remain lazy until selection or an expired readiness probe.

## Verification

After startup:

1. call `/health/live` and verify `{"status":"ok","config_version":4}`;
2. call `/health/ready` with an `orchestrator`+ token and inspect every
   configured pool and provider;
3. authenticate to `/v1/models` and confirm the client's expected virtual routes;
4. call `/v1/budget` (or `octoroute budget`) and confirm quota windows, active
   leases, and override state;
5. send a non-streaming `worker` request;
6. send a streaming `worker` request and verify opaque SSE completion;
7. send `auto` with `X-Octoroute-Privacy: local-only` while local admission is
   unavailable and verify that no provider credential or endpoint is touched;
8. canary each enabled HTTP (`/v1/chat/completions`, `/v1/messages` including
   local pools with `"messages"` capability, `/v1/responses`) or Codex provider
   route separately;
9. scrape `/metrics` with an `admin` token and retain request IDs in proxy logs.

Run the repository canary against the deployed listener:

```bash
OCTOROUTE_URL=https://octoroute.internal \
OCTOROUTE_API_KEY="$OCTOROUTE_API_KEY" \
OCTOROUTE_LOCAL_MODEL=worker \
OCTOROUTE_PROVIDER_MODEL=cloud-sota \
scripts/v4-canary.sh
```

Omit `OCTOROUTE_PROVIDER_MODEL` to test only the local-only boundary. Set
`OCTOROUTE_CHECK_BUDGET=yes` with an `orchestrator`+ key to also verify
`GET /v1/budget`. The script checks liveness (`config_version: 4`), active
readiness, model listing, local-only completion, local-only SSE, and the
optional explicit provider route without printing response bodies or placing
the bearer secret in curl's argument list.

Readiness verifies bounded authentication/reachability, but it is not a model
generation test. A successful explicit-route canary is still required before
directing production traffic.

## Live reload and rolling changes

Virtual model names are the client contract. Quota caps, squeeze curves,
clients, routes, pools, and providers can be updated without restarting
Octoroute by editing `config.toml` (and `.env` if needed), checking offline with
`octoroute check --config /opt/octoroute/config.toml`, and triggering an atomic
reload:

```bash
sudo systemctl reload octoroute
# or via the admin control plane:
octoroute reload
```

Reload continuity preserves active SQLite leases, quotas, cooldowns,
overrides, monotonic Prometheus counters, warm `loaded_model` affinity on
`resource_groups` keeping `prefer_loaded_model = true`, and live local HTTP
clients on in-flight `PoolLease` handles. If an upstream rate-limit event has
been resolved out of band, clear the active cooldown with
`octoroute cooldown clear <provider>`. Invalid configurations are rejected with
the previous runtime kept active.
Changes to `server.host`, `server.port`, or `server.state_db` log a warning and
require a full service restart to take effect.

For a local model replacement:

1. deploy the new member under a new or updated immutable revision;
2. verify its health, status/slot, input-token (if `exact`), and chat endpoints;
3. add/enable it in a pool with bounded capacity and reload;
4. canary through Octoroute;
5. remove the old member after in-flight streams and leases finish.

For provider changes, add the credential out of band, reload, canary an
explicit route, then adjust tier order. Local tiers must remain before
provider tiers.

## Upgrading from v3 and rollback

`config_version = 4` is a clean break with no v3 compatibility layer. Before
upgrading an existing v3 host:

1. keep the previous v3 binary and v3 `config.toml` as a rollback pair;
2. write a new `config_version = 4` config (`[[server.clients]]`,
   `server.state_db`, `[[routing.routes.tiers]]`, `probe_mode`, etc.) and update
   the systemd unit with `StateDirectory=octoroute octoroute/codex` and
   `ExecReload=/bin/kill -HUP $MAINPID`;
3. swap the binary and config, restart the service, and run `scripts/v4-canary.sh`.

To roll back to a previous release, stop the service, restore the matching
binary and config pair (and back up or retain `state.sqlite` separately), and
restart. Avoid restoring a configuration that names a model revision no longer
deployed.

Credential revocation is independent of binary rollback. Revoke suspected
provider keys immediately, update the environment, and reload or restart the
service.
