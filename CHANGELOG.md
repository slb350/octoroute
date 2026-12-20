# Changelog

<!-- markdownlint-disable MD024 -->

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [4.2.3] - 2026-12-20

### Changed

- Refresh the lockfile with 23 MSRV-compatible changes. Led by `rustls`
  0.23.48 → 0.23.49 (TLS 1.3 client key-share prediction, secure-first
  server key-exchange preference, and a fix for the 0.23.45 regression
  where a server rejected a post-`HelloRetryRequest` second `ClientHello`
  that dropped `pre_shared_key`), `hyper` 1.13.0 → 1.13.1 (http1 100
  Continue write ordering and `OnUpgrade` cancellation, http2 early-EOF
  propagation), and `tokio` 1.54.1 → 1.54.2 (runtime waker panic-safety
  fixes). Build-only `cc` 1.13.0 → 1.15.0 with `find-msvc-tools` 0.1.18,
  `getrandom` 0.4.3 → 0.4.4 (with `r-efi` 6 → 7.2.0), `rand` 0.10.4 →
  0.10.5 (weighted-index overflow fixes), the `tracing` 0.1.44 → 0.1.45
  family, and `libc`, `socket2`, `mio`, `indexmap`, `smallvec`,
  `httpdate`, `hyper-rustls`, `hyper-util`, `rustc-hash`, and `cpufeatures`
  point releases; the unused `syn` 2.0.119 lock entry is dropped.
  `cargo audit` and `osv-scanner` are clean before and after; no manifest
  requirement changes, and every advisory floor still resolves above its
  vulnerable range.

### Fixed

- **OpenAI-to-Anthropic translation accepts the documented `none` reasoning
  effort:** OpenAI's `ReasoningEffort` enum (current OpenAPI spec) and
  OpenRouter's reasoning guide (2026-12-19) both list `none` alongside the
  effort levels, and OpenRouter documents it as "Disables reasoning entirely" -
  the same request `reasoning: {"enabled": false}` makes. The adapter treated
  it as an unknown effort and failed the step closed, so a caller asking to
  turn reasoning off on an Anthropic-protocol tier got an `incompatible`
  rejection that spilled to the next route step (and its spend) or surfaced as
  a terminal error. `reasoning_effort: "none"` and
  `reasoning: {"effort": "none"}` now translate to an explicit thinking-off
  control that also beats a provider-configured `reasoning_effort` default,
  exactly like `enabled: false`; `effort: "none"` with a `reasoning.max_tokens`
  budget still fails closed as the documented mutually-exclusive pair,
  `effort: "none"` with `enabled: true` fails closed as a contradiction (the
  mirror of `enabled: false` with an effort level), and
  `minimal`/`max` remain `incompatible` because no verified Anthropic
  thinking-budget mapping exists for them.

## [4.2.2] - 2026-12-13

### Security

- Update serde_json to 1.0.157 and require that patched floor for downstream
  resolution (RUSTSEC-2026-0649, -0650 and -0659); replace yanked serde 1.0.229
  with 1.0.230.

### Fixed

- **OpenRouter Auto profile keeps the server-owned policy effective on the
  current router family:** OpenRouter's Auto Router family now includes
  `openrouter/auto-beta`, which reads per-request settings only from the
  `auto-beta-router` plugin id and silently ignores `auto-router` entries
  (Auto Router guide, 2026-12-12; `AutoRouterPlugin`/`AutoBetaRouterPlugin` in
  the OpenAPI spec pin both ids). The profile now writes its server-owned
  entry under the plugin id the configured `model` reads, so
  `model = "openrouter/auto-beta"` enforces `cost_tier` instead of silently
  routing on the default, more expensive policy. Duplicate entries of the
  owned id still fail closed; inert entries under the other slug's id stay
  preserved like every other unknown plugin field. A client `cost_tier`,
  `models`, `allowed_models`, or `excluded_models` on a
  `jev-router`/`decisions-router` entry is now removed as well: OpenRouter
  documents that `cost_tier` takes precedence over the `auto-router` entry's
  cost tier and replaces the shared routing policy with that tier, and that
  the model lists (`allowed_models` being the alias "matching the auto-router
  field name") narrow the router's candidates, so forwarding them let a
  caller override the server-owned policy the profile already strips from
  the `auto-router` entry.

- Fetch full history for diff-scoped mutation CI; numeric zero previously
  selected a shallow checkout and made the base commit unavailable.

### Changed

- Refresh immutable Rust toolchain and installer action pins.

## [4.2.1] - 2026-12-06

### Changed

- Refresh the lockfile with 16 MSRV-compatible updates, led by `rustls`
  0.23.46 → 0.23.48 (TLS 1.3 early-data record-boundary and QUIC
  session-ticket fixes, then post-quantum key-exchange reprioritization),
  `http` 1.5.0 → 1.6.0 (header validation and URI parsing fixes), and
  build-only `cc` 1.13.0 with `find-msvc-tools` 0.1.17 (Windows/MSVC and
  CUDA fixes). `cargo audit` and `osv-scanner` are clean before and after;
  no manifest requirement changes.
- Refresh the lockfile's `pin-project-lite` from yanked 0.2.18 to 0.2.19 so
  `cargo audit --deny warnings` passes again. It is a transitive dependency
  of the async stack; no manifest requirement changes.

### Documentation

- **OpenRouter `cost_tier = "max"`:** documented that OpenRouter's Auto Router
  guide now lists only `low`, `medium`, and `high` and routes `max` as `high`,
  while its API reference still lists `max` as the `[80, 100]` cost band, and
  corrected a code comment that presented the band as the whole story.
  Configuration and wire behavior are unchanged.

### Tests

- Pin `ProcessEnvironment::get` to the real process value and to `None` for an
  unset variable, catching the two survivors of the 2026-12-05 mutation sweep.

## [4.2.0] - 2026-12-01

### Added

- **Local pool native `/v1/messages` routing:** added `LocalCapability::Messages`
  (`capabilities = [..., "messages"]`) so local pools can serve native
  `POST /v1/messages` requests directly (supplying `default_max_output_tokens`
  when `max_tokens` is omitted and bounding input tokens conservatively); local
  pools now require `"chat"` or `"messages"`.
- **Validated `anthropic-beta` header passthrough:** `POST /v1/messages`
  validates, deduplicates, and forwards up to 16 comma-separated bounded ASCII
  identifiers in `anthropic-beta`, failing closed with `400` on malformed or
  oversized values.
- **OpenAI-to-Anthropic `parallel_tool_calls` and `json_schema` translation:**
  translates `parallel_tool_calls: false` to `tool_choice.disable_parallel_tool_use = true`
  (defaulting `tool_choice` to `{"type": "auto"}` when omitted, and rejecting
  `false` when `tools` is absent or `tool_choice` is `"none"`) and maps
  `response_format: {"type": "json_schema", ...}` to Anthropic
  `output_config.format` (accepting `strict: true`/omitted/`null` and failing
  closed on `strict: false`).
- **OpenAI Responses provider defaults:** `POST /v1/responses` applies
  configured HTTP provider defaults (`reasoning_effort` -> `reasoning.effort`,
  `temperature`, `max_tokens` -> `max_output_tokens`) when omitted by the caller.
- **Configurable OpenRouter Auto `cost_tier`:** added optional `cost_tier`
  (`low` | `medium` | `high` | `max`, defaulting to `low`) for
  `profile = "open_router_auto"` providers, rejecting `cost_tier` on all other
  profiles and provider kinds.
- **Control-plane and CLI enhancements:** added `octoroute check` for offline
  configuration/environment validation, `DELETE /v1/providers/{name}/cooldown`
  (`admin`) and `octoroute cooldown clear <provider>`, optional `protocol` and
  `mode` parameters on `POST /v1/leases` / `octoroute lease acquire`, and
  `route` / `until` filters plus `error_requests` aggregation on `GET /v1/usage`
  / `octoroute usage`.

### Changed

- **Per-member `max_active_sessions` enforcement & selection:** local pool
  request selection and `POST /v1/leases` enforce per-member
  `max_active_sessions` atomically in SQLite alongside pool and `resource_group`
  caps, preferring members with fewer active sessions.
- **Atomic reload continuity:** live config reloads (`SIGHUP` /
  `POST /v1/admin/reload`) preserve monotonic Prometheus counters and routing
  histograms, preserve warm `loaded_model` affinity on `resource_groups` keeping
  `prefer_loaded_model = true`, and carry the live local HTTP client on
  `PoolLease`.
- **Unified target exclusion directive:** `X-Octoroute-Exclude` is accepted as
  an alias for `X-Octoroute-Exclude-Targets`, and both accept `pool:<name>`,
  `provider:<name>`, or bare `<provider>` names.
- **Bounded inactive lease pruning:** periodic retention sweeps prune released
  and expired `leases` rows older than `server.usage_retention_days` in bounded
  batches without holding the SQLite lock across batches.
- **Configuration templates:** removed redundant `strategy = "least_loaded"`
  no-op lines from `config.toml` and `config.laptop.toml` and added an optional
  `# cost_tier` hint on `openrouter`.

### Deprecated

- `X-Octoroute-Exclude-Provider` is deprecated in favor of
  `X-Octoroute-Exclude-Targets` (or `X-Octoroute-Exclude`).
- `fabric.local_pools.strategy` remains accepted as a legacy no-op for
  `config_version = 4` compatibility and is omitted from default templates.

### Fixed

- **README drift:** updated `README.md` to document canonical
  `X-Octoroute-Exclude-Targets` (with `X-Octoroute-Exclude` alias) and align
  the CI mutation testing description with `AGENTS.md`, `docs/development.md`,
  and `scripts/mutants_scope.py`.
- **Local pool type aliases:** exposed `LocalPool` and `LocalPoolBuildError`
  aliases alongside `LlamaCppPool` and `LlamaCppPoolBuildError`.

## [4.1.0] - 2026-12-01

### Added

- **OpenCode Go HTTP provider profile (`profile = "opencode_go"`):** requires a
  validated per-conversation session ID before permit acquisition or credential
  lookup (failing closed as `incompatible` for stateless requests so multi-step
  routes can fall forward cleanly) and forwards it upstream in
  `x-opencode-session`.
- **Inbound `x-opencode-session` fallback:** when `X-Octoroute-Session` is
  absent, Octoroute accepts a validated `x-opencode-session` header as the
  session identifier for session pinning and OpenCode Go forwarding.
- **Explicit cloud `User-Agent`:** pooled cloud HTTP requests and readiness
  probes now send `User-Agent: octoroute/<version>`.

## [4.0.0] - 2026-11-29

### Added

- **Persistent SQLite WAL state store (`rusqlite`, bundled):** persists active
  session/lane leases, multi-window quota snapshots, reactive 429 cooldowns,
  TTL/until-reset admin overrides, and zero-prompt token usage events across
  restarts with an in-memory write-through control-state cache and linearizable
  batched usage writes.
- **Control-plane HTTP API and CLI subcommands:** `POST/GET /v1/leases`,
  `GET/DELETE /v1/leases/{id}`, `POST /v1/leases/{id}/heartbeat`,
  `GET /v1/budget`, `GET /v1/usage`, `PUT /v1/providers/{name}/quota`,
  `PUT/DELETE /v1/providers/{name}/override`, and `POST /v1/admin/reload`
  (alongside `SIGHUP`), plus thin `octoroute budget|lease|quota|override|reload|usage`
  CLI subcommands.
- **Multi-protocol data plane:** native Anthropic Messages passthrough on
  `POST /v1/messages` (accepting `Authorization: Bearer` or `x-api-key`) and
  native OpenAI Responses passthrough on `POST /v1/responses`, alongside
  `POST /v1/chat/completions` and client-filtered `GET /v1/models`.
- **Session pinning and tiered routing:** default `pin_policy = "strict"` (never
  silently switching provider or model mid-session), opt-in
  `same_model_replica` and `allow_context_escalation` policies, explicit
  `POST /v1/leases` plus implicit Turn-1 `X-Octoroute-Session` binding, ordered
  `[[routing.routes.tiers]]` with `ordered`, `most_headroom`,
  `soonest_reset_headroom`, and `least_lanes` strategies, `X-Octoroute-Exclude`
  and `X-Octoroute-Job-Id` headers, and bounded priority queueing
  (`queue_timeout_ms`, `max_queue_depth`).
- **Quota hysteresis, squeeze curves, and reactive 429 cooldowns:** per-provider
  multi-window `admit_cap_pct` / `hard_cap_pct` caps, declarative pre-reset
  squeeze schedules, sandboxed `quota_command` polling, `budget_exhausted`
  fallback trigger, and persistent reactive 429 cooldowns returning
  `X-Octoroute-Reset-At` and `Retry-After`.
- **Heterogeneous local pools and hardware groups:** pluggable `probe_mode`
  (`llama_cpp`, `strata`, `omlx`, `openai_compatible`), `context_admission`
  (`exact`, `estimate`, `skip`), shared `[[fabric.resource_groups]]` for
  multi-model host concurrency and loaded-model affinity, and connect-time
  DNS/IP CIDR validation (`server.trusted_local_cidrs`, optional
  `server.local_ca_cert_path`) canonicalizing IPv4-mapped IPv6 addresses.
- **Scoped static clients and hybrid fleet lanes:** `[[server.clients]]` with
  `inference`, `orchestrator`, and `admin` roles, optional `allowed_routes`,
  optional forced `privacy = "local_only"`, per-client `requests_per_minute`,
  and `external_managed` provider lanes for non-proxied native CLIs.
- **Zero-prompt passive token accounting and new Prometheus families:**
  streaming JSON/SSE token extraction without logging prompts or completions,
  plus `octoroute_fabric_tokens_total`, `octoroute_fabric_provider_quota_used_pct`,
  `octoroute_fabric_provider_quota_cap_pct`, `octoroute_fabric_provider_quota_stale`,
  `octoroute_fabric_provider_cooldown_active`, and
  `octoroute_fabric_target_active_sessions`.

### Changed

- **Breaking configuration schema (`config_version = 4`):** replaces v3
  `server.api_key_env` with `[[server.clients]]` and replaces flat
  `routing.routes.steps` with ordered `[[routing.routes.tiers]]`; no v3
  compatibility shim is retained.
- **Anthropic OpenAI-translation ergonomics:** explicitly accepts
  `stream_options` (`include_usage`), echoed assistant `reasoning_content`,
  empty string `""` `tool` results (while `null` and `[]` continue to fail
  closed), and tool function `strict: false` (`strict: true` continues to fail
  closed).
- **Readiness detail authorization and systemd unit:** `GET /health/ready` and
  `/health` now return per-pool and per-provider breakdowns only to
  `orchestrator`+ callers (and report `degraded` when a configured quota window
  is stale); `deploy/octoroute.service` adds `StateDirectory=octoroute octoroute/codex`
  and `ExecReload=/bin/kill -HUP $MAINPID`.
- **Canary script:** replaced `scripts/v3-canary.sh` with `scripts/v4-canary.sh`
  validating `config_version: 4` and optional `/v1/budget` verification.

### Security

- Upgraded bundled SQLite via `rusqlite 0.43` (`libsqlite3-sys 0.40.0`,
  `default-features = false, features = ["bundled"]`), staying free of
  `RUSTSEC-2026-0459` with zero `cargo audit` advisories.
- Enforced connect-time DNS/IP CIDR validation on local pool HTTP clients,
  rejected `/0` wildcard CIDRs and `.`/`..` identifiers, and isolated
  `quota_command` subprocesses in allowlisted process groups.

## [3.1.1] - 2026-11-29

### Changed

- Refresh 8 Rust 1.90-compatible lockfile packages: cc 1.12.0 with its
  find-msvc-tools 0.1.16, clap 4.6.10 (whose clap_builder 4.6.7 skew now matches
  at 4.6.10), h2 0.4.21, hyper 1.13.0, ipnet 2.12.3, and toml_parser 1.1.7.
  clap and h2 are direct requirements; hyper, ipnet and toml_parser are reached
  through axum, reqwest, hyper-util and toml, and cc with find-msvc-tools is a
  build dependency of ring. No advisory applied: cargo-audit and osv-scanner were
  clean before and after. Dependency requirements and the seven existing manifest
  security floors are unchanged.
- The HTTP refresh sits on the gateway's own paths. hyper 1.13.0 rejects a
  final body chunk shorter than `content-length`, drops `Content-Length` when
  a response also sends `Transfer-Encoding`, and strips every header named in
  each `Connection` header on the HTTP/2 path. h2 0.4.21 derives its default
  concurrent-reset-stream ceiling from the configured concurrent-stream limit
  (or a larger default when unset) with a 5-second window, lets one empty DATA frame
  follow a non-empty one, and releases stream windows when SETTINGS shrink them.
- toml_parser 1.1.7 errors instead of overflowing the stack for a document with
  many dotted keys, per its changelog. It arrives under the locked toml 0.9.12,
  so config parsing gains the fix without the semver-major move to toml 1.x.
  ipnet 2.12.3 rejects compressed IPv6 addresses with too many groups and IPv4
  octets with a leading zero, per the upstream `RELEASES.md`.
- cc 1.12.0 and find-msvc-tools 0.1.16 are locked for the ring build; the
  find-msvc-tools fixes (null `BSTR` guard, COM enumerator loop) are Windows-only
  and are not compiled for a supported target.

## [3.1.0] - 2026-11-23

### Changed

- Eliminate per-request JSON AST cloning (`GatewayRequest::body_value_for_model`) across local pools, OpenAI-compatible HTTP providers, the Anthropic adapter, and the Codex CLI adapter via zero-clone borrowed serialization (`BodyWithModel` and `FieldOverride`).
- Replace the mutex-guarded `BTreeMap` metric registry with pre-allocated lock-free atomic counter arrays and `std::fmt::Write` Prometheus rendering.
- Split Anthropic SSE translation into `anthropic/response/sse.rs`, serialize stream chunks from borrowed typed structs instead of `serde_json::json!` DOM trees, replace double `Vec::drain` buffer shifting with a single-pass offset cursor, and bound CRLF boundary scanning.
- Add a zero-copy single-chunk fast path and `content-length`-hinted coalescing in `bounded_response::read`.
- Precompute `/v1/models` route IDs once at service startup, precompute local pool token-count probe bodies, check local capabilities without per-admission `BTreeSet` allocation, make the safe response header allowlist `const`, serialize gateway error envelopes directly from borrowed structs, and relax Codex capture polling from 10ms to 50ms.
- Migrate `FabricUpstreamTransport` from `#[async_trait]` to native Rust RPITIT (`-> impl Future<...> + Send`), replace the `futures` umbrella dependency with `futures-core` and minimal `futures-util`, drop the unused `reqwest` `"json"` feature, and enable thin LTO, single codegen unit, and symbol stripping in `[profile.release]`.
- Configure `cargo-nextest`, `[profile.mutants]`, and `additional_cargo_args` in `.cargo/mutants.toml`, scope sibling unit-test modules under `src/` to their owning production files in `scripts/mutants_scope.py`, deduplicate config validation defaults and range checks, share cached test HTTP clients and configs, and remove obsolete tracked `.Codex/pr-reviews/` notes.

### Fixed

- Preserve the primary `CommandOutputTooLarge` and `CommandTimeout` errors in `provider::credential` if process-group cleanup fails afterward, matching `codex::process` and preventing a Darwin `P_WEXIT` cleanup race from masking oversized credential output as `CommandFailed`.

## [3.0.8] - 2026-11-22

### Security

- Update url from 2.5.8 to 2.5.9 and add a direct `url = "2.5.9"` manifest floor
  so downstream resolution cannot select a version affected by RUSTSEC-2026-0592
  (GHSA-hrj5-67jp-wqp9), whose OSV record covers every url release from 0.0.0-0 up
  to the 2.5.9 fix and names two functions, `url::Url::origin` and
  `url::quirks::origin`. In 2.5.8 and earlier `Url::origin()` handled a `blob:` URL
  by parsing its path as another URL and calling itself on the result whatever that
  inner URL's scheme was, `blob:` included, one stack frame per prefix and no depth
  limit: `Url::parse()` accepts 10,000 `blob:` prefixes followed by
  `https://example.com/` (50,020 bytes) and `Url::origin()` on it overflowed the
  default 2 MiB stack of a spawned thread. A stack overflow aborts the whole
  process and `catch_unwind()` does not catch it, so a single URL crashes any
  program that calls the function on untrusted input. The patched 2.5.9 follows the
  URL Standard, as servo/rust-url#1186 does: the inner origin is taken only when
  the scheme is `http`, `https` or `file`, an opaque origin otherwise, and the
  function never calls itself.
- Require `url ^2.5.9` in this manifest rather than only in `Cargo.lock`, because
  no parent range excludes the affected release: reqwest requires `url ^2.4`, and
  tower-http and wiremock require `^2.5`, each of which still resolves 2.5.8 for a
  consumer whose lockfile predates the patch. `cargo update --precise 2.5.8 -p url`
  is now refused by this crate's own requirement. The default features stay on so
  the resolved `url` feature set (`default`, `std`) is unchanged.
- The gateway and its locked reqwest 0.12.28 and tower-http 0.6.11 versions
  call neither affected function. The manifest floor protects library
  consumers that call `Url::origin()` or `url::quirks::origin()` on
  client-supplied URLs.

### Changed

- Refresh 17 Rust 1.90-compatible lockfile packages: bytes 1.12.2, cc 1.11.3,
  clap 4.6.9, clap_derive 4.6.9, clap_lex 1.1.2, form_urlencoded 1.2.3,
  hashbrown 0.17.2, pin-project-lite 0.2.18, rand_pcg 0.10.3, regex 1.13.2,
  regex-automata 0.4.19, regex-syntax 0.8.12, smallvec 1.16.6,
  toml_parser 1.1.6+spec-1.1.0, url 2.5.9, uuid 1.29.3 and zeroize 1.9.2. url and
  uuid are direct dependencies; form_urlencoded 1.2.3 is the sibling crate of the
  same rust-url release. bytes, hashbrown, pin-project-lite and smallvec arrive
  through the hyper/axum/h2 stack, regex-automata and regex-syntax through
  tracing-subscriber's `matchers` filter and wiremock, toml_parser through toml,
  and zeroize through secrecy and rustls-pki-types, so all are linked into the
  binary. clap 4.6.9 and clap_lex 1.1.2 are linked and clap_derive 4.6.9 is the
  build-time proc-macro front end for the CLI. regex 1.13.2 reaches us only
  through wiremock, so it is compiled for the test binaries and not the shipped
  one, and cc 1.11.3 stays a build dependency of ring, shaping how the binary is
  compiled without being linked in. rand_pcg 0.10.3 is locked but not built for
  any target of this crate's feature set - it sits on reqwest's disabled HTTP/3
  path, and `cargo tree --target all -i rand_pcg@0.10.3` resolves no path.
- Refresh 11 Rust 1.90-compatible lockfile packages: bumpalo 3.20.4, cc 1.11.2,
  errno 0.3.15, itoa 1.0.19, mio 1.2.5, rand 0.10.4, rustls-pki-types 1.16.0,
  rustls-webpki 0.103.17, syn 3.0.10, uuid 1.29.2 and webpki-roots 1.0.12.
  uuid and the two TLS floors, rustls-webpki and webpki-roots, are direct
  dependencies. itoa arrives through serde_json, http, hyper, axum,
  serde_path_to_error and serde_urlencoded, errno through rustix and
  signal-hook-registry, mio through tokio, and rustls-pki-types through rustls,
  rustls-webpki, webpki-roots and reqwest, so each is linked into the binary.
  syn 3.0.10 is build-time only, the proc-macro front end for serde_derive,
  thiserror-impl, tokio-macros, clap_derive, async-trait, displaydoc,
  futures-macro, zerovec-derive and their peers, and bumpalo arrives only
  through wasm-bindgen-macro-support for wasm32 targets. cc 1.11.2 stays a
  build dependency of ring, so it shapes how the binary is compiled and is not
  linked in. rand 0.10.4 is locked for reqwest's optional quinn and quinn-proto
  HTTP/3 path, which this crate's feature set does not enable; `cargo tree
  --target all -i rand@0.10.4` resolves no path for any target. No advisory
  applied: cargo-audit and osv-scanner were clean before and after across the
  same 210 dependencies, so no manifest floor changed and the crate version is
  unchanged. Two upstream changes are worth an operator's attention: the
  rustls/webpki-roots 1.0.12 release notes remove six retired trust anchors
  (Buypass Class 2 and Class 3, DigiCert Trusted Root G4, QuoVadis Root CA 1 G3
  and 3 G3, and Certigna Root CA), and the rustls/pki-types 1.16.0 release
  notes make `DnsName` reject a final label that is a hex number and strip a
  trailing dot, which is what rustls validates a provider hostname against.
- Refresh 7 Rust 1.90-compatible lockfile packages: cc 1.11.1, mime 0.3.18,
  serde_spanned 1.1.3, smallvec 1.16.5, toml_writer 1.2.0+spec-1.1.0,
  uuid 1.29.1 and winnow 1.0.5. cc is only a build dependency of ring, so it
  shapes how the binary is compiled and is not linked in; mime arrives through
  axum and axum-core, serde_spanned, toml_writer and winnow (via toml_parser)
  through toml, smallvec through hyper, idna, url and tracing-subscriber, and
  uuid is the direct dependency behind the gateway request ID and the
  generated `chatcmpl-` response IDs. No advisory
  applied: cargo-audit and osv-scanner were clean before and after, so no
  manifest floor changed and the crate version is unchanged.

### Documentation

- Complete the metric-family inventory in `AGENTS.md`. The `Metric families`
  list named eight families, and four of those only through the compressed
  form `octoroute_fabric_provider_{admissions,responses,fallbacks,probes}_total`,
  while the registry renders eleven: `octoroute_fabric_runtime_info`,
  `octoroute_fabric_pool_enabled`, and `octoroute_fabric_provider_enabled`
  were absent and the four provider counters were not spelled out. The
  existing test that pins `docs/api-reference.md` and `docs/observability.md`
  to the rendered `# TYPE` lines now checks that `AGENTS.md` names every family.
- Clarify the proxy invariants in `AGENTS.md`. The gateway replaces the route
  name with the destination model and enforces the configured OpenRouter Auto
  policy. Provider request defaults and reasoning-capable pool defaults fill
  in for absent caller controls. Document when the Anthropic adapter rejects
  incompatible thinking and sampling settings.
- Include `AGENTS.md` in the published crate so its documentation tests can run
  from the packaged source.
- Complete the gateway response header inventory in `AGENTS.md`. The
  authoritative list named only `X-Octoroute-Destination`,
  `X-Octoroute-Reason`, `X-Octoroute-Upstream`, `X-Octoroute-Request-Id`, and
  `X-Request-Id`, but the service has emitted six more since the v3 routing
  work: `X-Octoroute-Route`, `X-Octoroute-Target`, `X-Octoroute-Pool`,
  `X-Octoroute-Member`, `X-Octoroute-Model-Revision` (local responses), and
  `X-Octoroute-Provider` (cloud responses). A new service test pins the
  `AGENTS.md` contract to the emitted header set so the instructions cannot
  drift from the runtime again.
- Correct the `X-Request-Id` description in `docs/api-reference.md` and
  `docs/observability.md`. Both claimed an allowlisted upstream request ID was
  preserved, but the transport's response header allowlist drops an upstream
  `x-request-id`, so the header always carries the gateway UUID. The docs now
  point to `x-generation-id` and `openai-request-id` for upstream identifiers.

## [3.0.7] - 2026-11-03

### Changed

- Refresh 11 Rust 1.90-compatible lockfile packages: log 0.4.35, rustix 1.1.6,
  utf8_iter 1.1.0 with its new utf_types 1.0.0 dependency, and the wasm32-only
  wasm-bindgen set (wasm-bindgen 0.2.130, wasm-bindgen-futures 0.4.80,
  wasm-bindgen-macro, wasm-bindgen-macro-support and wasm-bindgen-shared
  0.2.130, js-sys 0.3.107, web-sys 0.3.107). The first three paths are linked
  into the binary through tracing and reqwest, tempfile, and url/idna; the
  wasm-bindgen set is locked for reqwest's wasm32 targets and never compiled
  for a supported target. No advisory applied: cargo-audit and osv-scanner were
  clean before and after, so the crate version is unchanged.

### Fixed

- Track OpenRouter's current Auto Router contract in the `open_router_auto`
  profile. OpenRouter deprecated `cost_quality_tradeoff` in favour of the
  `cost_tier` band set and gives a request `cost_tier` precedence over the
  deprecated knob. The profile now writes its server-owned policy as
  `cost_tier = "low"`, the `[0, 20)` cost-percentile band that matches the
  cost ceiling of the `cost_quality_tradeoff = 9` it wrote before, so the
  routing policy is unchanged. It also removes the client-controlled steering
  fields `allowed_models`, `excluded_models`, `cost_quality_tradeoff`,
  `enabled`, and `pin_model` from the `auto-router` plugin and overwrites a
  client `cost_tier`. Previously a client could override the operator's cost
  policy with its own `cost_tier`, narrow the router's model set with
  `excluded_models`, switch the policy off with `enabled: false`, or pin a
  model named in its own conversation history with `pin_model`.

## [3.0.6] - 2026-10-27

### Security

- Update rustls-webpki from 0.103.15 to 0.103.16 and webpki-roots from 1.0.9 to
  1.0.11, and add direct manifest floors so downstream resolution cannot select
  a version affected by RUSTSEC-2026-0382 or RUSTSEC-2026-0381 (CVE-2026-111943).
  Affected certificate verification accepted paths containing the distrusted
  emSign intermediate public keys, whose private keys are now well known, and the
  bundled root store shipped the `emSign ECC Root CA - G3` root that permits such
  a path. rustls requires `rustls-webpki ^0.103.14` and reqwest and hyper-rustls
  require `webpki-roots ^1`, so neither parent range excludes the affected
  version and the floor has to be ours.

### Changed

- Refresh 18 Rust 1.90-compatible lockfile packages: cc 1.10.0,
  find-msvc-tools 0.1.15, the icu4x 2.4.0 set (icu_collections,
  icu_locale_core, icu_normalizer, icu_normalizer_data, icu_properties,
  icu_properties_data, icu_provider), smallvec 1.16.4, tinystr 0.8.5,
  tokio 1.54.1, uuid 1.29.0, yoke 0.8.4, zerovec 0.11.9, zerovec-derive 0.11.7,
  and the two packages above.

### Fixed

- Correct the authoritative source layout in AGENTS.md. It was missing
  `src/lib.rs`, the fabric's `process_group.rs` and `unknown_types.rs`, and
  `tests/source_hygiene.rs`: the layout predates the hygiene test and never
  named it, while the two production modules and the library target were
  omitted when it was first written. The layout now states its naming
  convention, and a source-hygiene test keeps it two-way accurate, so a
  renamed, deleted, or newly added first-level file fails the build until the
  authoritative instructions name it.

## [3.0.5] - 2026-10-19

### Security

- Update rustls from 0.23.45 to 0.23.46 and raise the direct manifest floor so
  downstream resolution cannot select versions affected by RUSTSEC-2026-0346,
  RUSTSEC-2026-0347, RUSTSEC-2026-0348, or RUSTSEC-2026-0349: TLS session
  secrets exposed through `Debug` impls, an unauthenticated downgrade to
  classical key exchange, unauthenticated Brotli certificate decompression
  allocating up to 1 GiB, and application data sent to the outer server after
  ECH rejection.

### Changed

- Refresh 5 Rust 1.90-compatible lockfile packages: equivalent 1.0.3,
  libc 0.2.191, syn 3.0.9, tokio 1.53.3, and unicode-ident 1.0.27.

### Fixed

- Correct the development guide, which still named ai-1 as the host whose lock a
  remote mutation run holds. Mutation offloads run on homelab-1.

## [3.0.4] - 2026-10-12

### Fixed

- The crates.io publish job runs in a `release` environment that deploys only from `v*` tags, which only repository admins can create, as crates.io recommends for trusted publishing, so a copy of the workflow anywhere else cannot obtain a publishing token.
- Close the lock-holder fixture's captured stdout after reaping it, removing
  Python `ResourceWarning` noise from mutation-workflow tests.
- Teach actionlint the verified custom labels of the self-hosted mutation
  runner so the repository-wide workflow lint passes.
- Correct the API reference against the shipped runtime. It now documents
  `n_predict` taking precedence over `max_completion_tokens` and `max_tokens`
  for the local output budget, and the `400` a local pool step returns for a
  negative `n_predict`.
  For readiness it documents the `ready`/`degraded`/`not_ready` aggregate, the
  per-target breakdown that only an authenticated caller receives, the
  five-second snapshot cache, and the `token_count_unavailable` and
  `unauthenticated` pool values. The provider probe mapping is now accurate:
  `400` reports `unavailable`, `401`/`403`/`407` report `unauthenticated`, and
  a `404` is checked against the inference URL. The status list now includes
  `408` and the credential-rejection `502`, and the reference explains how the
  governing rejection is chosen. It also names every rendered metric family;
  it had listed only the four provider counters. A unit test now fails when a
  rendered family is missing from the API reference or the observability guide.
- Correct AGENTS.md, which still allowed the `.local` member hostnames that
  validation refuses; members must be IP literals. AGENTS.md and the
  configuration guide now also say that a `407` discards a cached provider
  credential, just as `401` and `403` do.

### Changed

- Mutation testing moved to homelab-ai-1, where every mutation workload now runs. The eight GitHub-hosted shards became one sweep on this repository's `octoroute-mutants` runner there, which starts from a clean checkout and never runs for pull requests from forks. `just mutants` and the hook offload to the same role instead of homelab-1.
- The mutation scripts are now drep's five, copied with this repository's role. Hosted and local runs share the role's host lock, a second run in one checkout waits for the first instead of deleting its results and scratch, and each checkout mirrors into its own directory on ai-1. A commit with no staged Rust changes exits before the lock. The staged hook mutation-tests what is being committed: it writes the index to a tree, builds a copy of that tree on ai-1 or locally, and fails if the index changed during the run, because `git commit` reads the index after the hook. Unstaged edits and untracked files no longer reach the run. The hook still refuses a working tree that differs from the index before fmt and clippy, which read it; that check now lives in the hook rather than the shared scripts. Their tests are drep's contract and lock tests plus behavioural tests of cleanup, the verdict, the snapshot and the hook.
- Mutation offloads go only to homelab-ai-1. `DREP_MUTANTS_HOST` is removed and the transport owns the host: callers use `ai1_ssh`, `ai1_push` and `ai1_pull`, which accept only the options the scripts use, in place of `ssh` and `rsync` wrappers that parsed every argument for a host. A host set in `DREP_MUTANTS_HOST` had no role unit to name the host lock, so the session aborted without running or falling back.
- The `endless-codex` test fixture stops by itself after thirty seconds instead of writing until killed, so a copy left behind by a mutant that breaks the process-group kill no longer spins. That was the reason for the orphan reaper in `scripts/mutants-run.sh`, which is gone.
- Refresh 18 Rust 1.90-compatible lockfile packages and advance the immutable
  mutation-installer action pin to v2.87.17.
- Refresh 15 further Rust 1.90-compatible lockfile packages, including
  hyper-rustls 0.27.10, hyper-util 0.1.21, smallvec 1.16.2, and thiserror
  2.0.21. Advance the immutable mutation-installer action pin to v2.87.21.
- Refresh 10 further Rust 1.90-compatible lockfile packages, including
  yoke-derive 0.8.4, which replaces the yanked 0.8.3, tokio 1.53.2,
  uuid 1.27.0, quinn-proto 0.11.19, and quinn-udp 0.5.16.
- Refresh 13 further Rust 1.90-compatible lockfile packages, including
  cc 1.8.0, h2 0.4.20, hyper 1.12.0, serde_json 1.0.154, syn 3.0.7,
  tokio-util 0.7.20, uuid 1.28.0, and zeroize 1.9.1.
- Advance the immutable action pins: `dtolnay/rust-toolchain` (retries rustup checksum failures and passes its inputs through environment variables), `taiki-e/install-action` v2.87.26, and `actions/download-artifact` v8.0.2. The `rust-toolchain` pin comments now carry the pinned commit's date.

## [3.0.3] - 2026-09-19

### Security

- Update rustls from 0.23.44 to 0.23.45 and add a direct manifest floor so
  downstream resolution cannot select versions affected by RUSTSEC-2026-0285,
  which accepted TLS 1.3 handshake messages across encryption-level boundaries.

## [3.0.2] - 2026-09-13

### Security

- Update rustls from 0.23.43 to 0.23.44, bringing correct server-certificate
  name verification after ECH rejection and owner-only permissions for newly
  created key-log files into Octoroute's shared outbound TLS stack.

### Changed

- Refresh five Rust 1.90-compatible lockfile packages and advance the immutable
  Rust toolchain and mutation-installer action pins to their reviewed current
  revisions.
- Stop running `cargo-mutants` for every ordinary CI revision. Added, modified, deleted, and
  renamed inline tests now run the owning source files' mutants; integration tests, fixtures,
  snapshots, and ambiguous mappings fall back to the full sweep. Production-only revisions
  skip mutation, while manual dispatch and the fifth-day monthly schedule always sweep the tree.
  Failed runs retain a bounded repair report for the following day's autonomous repair PR.

### Fixed

- Correct the README fallback contract: `unauthenticated` is a seventh, opt-in fallback trigger, and a missing or rejected upstream credential falls forward when a route configures it instead of always returning to the client.
- Fill README gaps against the runtime: the `X-Octoroute-Reason` and `X-Octoroute-Upstream` response headers, `OPENAI_API_KEY` in the quick-start env sample, the inbound per-minute rate limit, the pool/routing-duration metrics coverage, the optional `first_byte_timeout_ms` knob, and the full seven-command CI gate. Align AGENTS.md with `config.laptop.toml`'s loopback member address.

## [3.0.1] - 2026-08-29

### Fixed

- Stop shipping `rust-toolchain.toml` in the published crate. rustup honours that file in an extracted crate, so building or `cargo install`ing 3.0.0 could pull the consumer onto the 1.97.1 toolchain and trigger a download they did not ask for.

### Changed

- Exclude dev-only files from the crate: internal review notes, the mutation-sweep scripts, git hooks, CI workflows, design plans, and the local lint and build config. 121 files down to 104. No code change.

## [3.0.0] - 2026-08-29

### Added

- Build the executable v3 runtime with authenticated OpenAI-compatible ingress,
  virtual-model discovery, local-pool admission, and held-first-byte streaming.
- Add a lazy HTTP provider registry with isolated credentials and concurrency,
  bounded timeouts, schema-preserving OpenAI-compatible dispatch, explicit
  OpenRouter Auto shaping, ordered pre-commit fallback, provider readiness, and
  bounded response headers. Unsupported request features and missing
  credentials fail closed without prompt disclosure.
- Add explicit Anthropic Messages translation for system/developer and chat
  messages, function tools and history, reasoning, sampling, errors,
  non-streaming responses, usage, and fragmented SSE.
- Add a locked-down Codex CLI provider with ChatGPT-auth diagnostics, a filtered
  child environment, ephemeral read-only execution, disabled integrations,
  bounded JSONL lifecycle parsing, and OpenAI response translation.
- Add cached, coalesced, bounded provider authentication/reachability probes;
  fixed-label admission, response, fallback, and probe counters; representative
  OpenCode-style provider integration tests; and a deployment canary script.
- Bound virtual and physical model identifiers, credential-command argv,
  upstream deadlines, and member/provider concurrency; reserve `auto` for the
  default-route alias; reject duplicate route targets; and require successful
  Codex diagnostics before readiness.
- Apply local-pool reasoning defaults when callers omit reasoning controls and
  reject multi-choice requests before Codex prompt disclosure.
- Reject invalid local-member bearer credentials before the listener binds.
- Add `first_byte_timeout_ms` to local pools and providers, bounding how long a
  hung upstream holds its member and inbound permits before the route falls
  forward. Unset by default; configure it only from measured behaviour.
- Add `token_count_timeout_ms` to local pools so tokenizing a large prompt no
  longer shares the two-second health-probe deadline.
- Add `octoroute_fabric_pool_admissions_total{pool,state}`,
  `octoroute_fabric_pool_fallbacks_total{pool,trigger}`,
  `octoroute_fabric_routing_duration_seconds`, and
  `octoroute_fabric_unknown_upstream_types_total{adapter}`. Local spillover to
  the next route step now emits a tracing warning.
- Add `ProviderAdmissionState::Unauthenticated` and the matching
  `unauthenticated` fallback trigger, outside the default trigger set, so an
  expired credential surfaces instead of silently rerouting traffic and spend.
- Add `PoolAdmissionState::TokenCountUnavailable`, distinguishing a member whose
  token-count endpoint has gone missing from an unreachable one.
- Report `degraded` from `/health` when some configured target is unavailable
  while others still serve.
- Wire `cargo-mutants` into the tracked pre-commit hook, the justfile, and CI,
  replacing a benchmark-compilation job that compiled nothing. The documentation
  build with `RUSTDOCFLAGS: -D warnings` remains a separate CI job.

### Changed

- Make version 3 the only executable/configuration contract: `config.toml`, the
  CLI generator, laptop profile, startup path, crate metadata, public
  integration tests, and operator documentation now use the inference fabric.
- Move reusable environment, capability, privacy, HTTP-limit, error, and
  held-first-byte streaming primitives under neutral or fabric ownership.
- Make route order the sole provider preference contract and remove the inert
  provider-priority field.
- Give the hardened systemd service an explicit private `CODEX_HOME` state
  directory so ChatGPT-managed Codex readiness works with `ProtectHome=true`.
- Align the workstation profile with the shipped loopback llama.cpp service.
- **Breaking:** client `model` values are route names, not provider slugs. v2
  accepted `provider/model` passthrough such as `openrouter/auto`; v3 resolves
  the provider from the route, so identifiers are restricted to letters, digits,
  dots, underscores, and hyphens and a slug returns 400. Point clients at a
  configured route (`auto`, `auto-route`, `cloud-sota`) instead.
- **Breaking:** `/health/ready` and `/health` return the per-pool and
  per-provider breakdown only to an authenticated caller. Anonymous callers get
  the status code and aggregate. Readiness is also cached briefly, so an
  anonymous caller cannot drive `codex doctor` spawns and credentialed `/models`
  probes at request rate.
- Enable thinking on Anthropic providers only when the caller sends a reasoning
  control or the provider config sets `reasoning_effort`, and cap the budget at
  half of `max_tokens` so a real answer allowance remains. Sampling controls are
  dropped when thinking is on, which the Anthropic API requires.
- Inject `reasoning_effort` only into OpenAI-protocol providers explicitly
  configured for it, rather than from the route default.
- Forward the upstream `error.message` and `error.type` from Anthropic error
  responses instead of replacing them with a fixed message.
- Refuse upstream redirects. The provider credential travels in a custom
  `x-api-key` header, which reqwest does not strip across origins, so a 3xx is
  now a pre-commit failure.
- Share one pooled rustls client across local probes, local inference, and every
  provider.
- Require local pool members to be on a loopback, private-range, or `.local`
  address, so a public member cannot satisfy `X-Octoroute-Privacy: local-only`.
- Filter a route declaring `privacy = "local_only"` to local steps whether or
  not the caller sent the header.
- Give `cloud-sota` the `incompatible` trigger so an image, audio, or video
  request falls through Codex to OpenRouter instead of returning 503.
- Print startup failures with `Display` and exit non-zero, and initialize
  telemetry before service construction.
- Raise the `zerovec-derive` manifest floor to 0.11.6, matching what 2.2.2
  states for unlocked builds.
- Child-process execution moved from `codex/mod.rs` into `codex/process.rs`, keeping both files inside the 600-line limit.

### Removed

- Remove the runtime version switch and the superseded single-local/OpenRouter
  service, semantic forecaster, calibration command, session latch, metrics,
  configuration parser, transport, documentation, and tests.

### Fixed

Resolve the PR #11 review: 9 functional and contract findings, 11 test-coverage
gaps, and 45 smaller findings. The suite grew from 126 tests to 212.

- Honour a caller's `n_predict` as the local output-token budget. llama.cpp's
  `oaicompat_chat_params_parse` gives `n_predict` precedence over `max_tokens`
  on the endpoint Octoroute proxies, so a request carrying it was budgeted at
  the pool default while the member attempted the larger value. The
  input-plus-output-plus-reserve guarantee did not hold.
- Treat a request-caused 4xx from `/v1/chat/completions/input_tokens` as a
  request rejection instead of member incapability. The token-count endpoint
  applies the chat template, so a template rejection is deterministic across
  members, yet it was retried against each one, reported as an unhealthy pool,
  and spilled to a paid provider. A 404 or 501 still reports the endpoint
  missing.
- Record `octoroute_fabric_pool_fallbacks_total` when an admitted local member
  fails before commitment. Only admission-time rejections were counted, so a
  member that accepted work and then failed was invisible in the one metric
  that reports local capacity spilling to cloud.
- Fall forward on a dispatch-time provider 401 or 403 when the route opts into
  `unauthenticated`, which was previously honoured at credential resolution but
  not at credential rejection, and stop returning an upstream 401 in a form a
  client reads as its own credential failing.
- Map a Codex CLI authenticated with an API key rather than a ChatGPT
  subscription to `unauthenticated` instead of `unhealthy`, so the
  misconfiguration surfaces rather than silently redirecting traffic and spend
  through the default fallback set.
- Apply the Anthropic adapter's fail-closed rule to nested objects. Unknown keys
  inside messages, content blocks, tool and function objects, and `reasoning`
  were dropped, so `reasoning: {"enabled": true}` produced a non-thinking
  request and `function.strict` was discarded. `reasoning.enabled` and
  `reasoning.max_tokens` now map onto the thinking budget.
- Reject a local request whose output reservation cannot fit the context window
  before probing any member, so a verdict the configuration already determined
  no longer discloses the prompt.
- Bound the local probe body reads, the credential-command total wait, and
  environment variable name length, all of which were unbounded against
  upstream-controlled or operator-controlled input.
- Skip an `input_json_delta` whose `content_block_start` was skipped, rather
  than failing the stream. Deltas arrive after the response has committed, so a
  future Anthropic block type carrying partial tool arguments turned a complete
  generation into a truncated one for a client already reading it.
- Correct a range of error classifications: a local upstream 429 now uses the
  `rate_limited` trigger, a terminal route error reports the rejection that
  governed the route rather than the last step's state, `no_eligible_target`
  carries an error type consistent with its 503, an incomplete request body is
  no longer reported as too large, and gateway-side translation failures are no
  longer labelled client errors.
- CI mutation shards are now shifted to cargo-mutants' zero-based `k/n` indexing: the one-based matrix passed `8/8` straight through, failing that shard as an argument error and never running shard `0/8`.
- Executable test fixtures are written from a child process, eliminating the Linux-only `ETXTBSY` spawn flake that failed mutation baselines and could record an uncaught mutant as caught.
- `ProcessGroup` is one cross-platform type with cfg'd blocks instead of a `cfg(not(unix))` module the sweep could never compile, and a test now pins that dropping the guard kills the whole process group. A zero nested `reasoning.max_tokens` is pinned to the nested parser's own rejection label rather than the downstream affordability check's.
- A group signal that fails with `EPERM` is treated as an already-terminated group only once our own leader has exited. Darwin reports `EPERM` rather than `ESRCH` for a recycled pgid, so Codex cleanup failed on roughly one run in ten and returned `Process` in place of the `OutputTooLarge` or `Timeout` that had triggered it. A leader still running that we may no longer signal stays a failure: `api_key_command` runs an operator's own executable, and one that changes credentials must not report a clean shutdown.
- Codex cleanup failure no longer replaces the error that caused cleanup. The route's fallback policy reads that trigger, so the substitution changed routing decisions for a request that had actually hit a bound.
- `scripts/mutants-run.sh` now reaps processes the sweep spawned and could not kill itself, on entry and on its EXIT trap. The mutants that disable the process-group kill path are the ones that time out, so their fixture outlives the run; two `endless-codex` spinners were found holding 15 CPU-minutes. Trashing scratch directories had no process-side counterpart.
- The three remaining `#[cfg(all(test, unix))]` gates are now bare `#[cfg(test)]`, so cargo-mutants stops reporting five test helpers as production mutants. `tests/source_hygiene.rs` fails the build if either that gate or a `cfg(not(unix))` module reappears.

### Security

- Parse route steps before duplicate-checking them, so raw unvalidated
  configuration text is never interpolated into an error message. A step
  carrying a planted secret or a newline reached stderr.
- Add the missing coverage for the upstream redirect refusal. The check that
  keeps a provider credential from following a 3xx cross-origin had no test, and
  deleting it passed the whole suite.
- Assert that the inbound bearer never reaches an upstream. The existing
  matchers asserted the correct upstream credential was present, not that the
  inbound one was absent, so a regression forwarding both would have passed.
- Stop an upstream claiming `x-request-id` on a committed response, and make
  `insert_header` fail closed rather than panicking on the request path.

## [2.2.2] - 2026-08-23

### Security

- Update `zerovec-derive` from 0.11.4 to 0.11.6 and `zerovec` from 0.11.7
  to 0.11.8, fixing the high-severity invalid multi-element ULE validation
  described by GHSA-7fx9-626j-vqph. The vulnerable validator could accept
  invalid bit patterns and permit undefined behavior. Manifest floors also
  protect builds that do not consume Octoroute's tracked lockfile.

### Changed

- Refresh other Rust 1.90-compatible locked dependencies, including
  `quinn-proto` 0.11.17, `icu_provider` 2.3.1, `uuid` 1.25.0, and their
  companion maintenance releases.

## [2.2.1] - 2026-08-22

### Security

- Constrain the HTTP/2 transport graph to `h2` 0.4.16 or newer and lock
  0.4.18, preventing unbounded processing of empty DATA frames described by
  RUSTSEC-2026-0258. The manifest floor also protects downstream builds that
  do not consume Octoroute's tracked lockfile.

### Changed

- Pin the development toolchain to Rust 1.97.1 while retaining Rust 1.90 as
  the minimum supported version and explicit CI compatibility target.
- Refresh Rust 1.90-compatible locked dependencies, including Futures 0.3.34,
  rustls-webpki 0.103.14, ICU4X 2.3.0, and their companion packages.

## [2.2.0] - 2026-08-14

### Changed

- Replace binary local-model route selection with a strict local-success
  forecast and deterministic, configurable threshold policy. Shadow remains
  the default while the provisional thresholds await labeled calibration.
- Add a versioned local model capability card derived from configured local identity
  and capabilities, including measured limitations and anti-framing guidance;
  calibration binds rows to a SHA-256 fingerprint of the rendered card.
- Expose bounded local-success probability histograms by semantic mode and
  capability boundary without using generated text as metric labels.
- Add an offline `calibrate` command for strict labeled JSONL artifacts,
  calibration bins, Brier score, threshold sweeps, baseline comparison,
  latency, cloud outcomes, and estimated cloud cost. Bin bounds are explicit,
  and online/offline threshold equality shares one roundoff-safe comparator.
- Add shadow-only deterministic trajectory evidence from strict, paired typed
  tool results, with bounded error, recovery, environment, test, and context
  signals and fail-closed abstention.
- Add an opt-in enforced-mode cloud-only session latch using consecutive hard
  forecast evidence, bounded SHA-256-hashed state, TTL expiry, deterministic
  eviction, and forced-local overrides.
- Add deterministic request-ID-based shadow sampling with a full-observation
  default, bounded sampled/skipped metrics, and enforced-mode isolation.

### Fixed

- Bind capability cards and calibration artifacts to a required immutable local
  model revision, so changing weights under a stable alias invalidates prior
  calibration.
- Keep calibration failures bounded for malformed UTF-8, reject cloud costs
  that cannot produce finite reports, and align offline bins with Prometheus's
  upper-inclusive deciles.
- Sweep expired session state on every latch operation and preserve active
  latches under capacity pressure by evicting pending entries only.
- Expose a dedicated gateway correlation header without overwriting safe
  upstream request IDs, and restore lowercase `RouteDestination`
  deserialization for downstream callers.

## [2.1.2] - 2026-08-08

### Fixed

- Fail closed to cloud for automatic requests with malformed message objects,
  roles, content shapes, or typed content blocks instead of treating them as
  plain local chat.
- Require local tool capability for tool-call history even when the current
  request omits top-level tool definitions.
- Restrict locally eligible typed content to llama.cpp's verified Chat
  Completions block names and shapes, preventing unsupported aliases from
  reaching a capability-enabled local upstream.

## [2.1.1] - 2026-08-02

### Security

- Refresh the locked runtime dependency graph to `rustls` 0.23.43, which
  fixes a pre-authentication panic in the non-default aws-lc-rs stateless
  resumption ticketer and two QUIC validation or panic defects. Octoroute's
  current reqwest TLS path uses the unaffected ring provider.
- Update `http` to 1.5.0 so URI path-and-query parsing enforces its maximum
  length consistently.

### Changed

- Refresh six additional Rust 1.90-compatible lockfile dependencies covering
  CLI help, proc-macro, IP subnet iteration, and TOML parsing fixes.

## [2.1.0] - 2026-08-01

### Added

- Add `routing.semantic_mode` with `disabled`, `shadow`, and `enforced`
  behavior so operators can bypass or evaluate semantic classification before
  allowing it to select cloud.
- Expose bounded `octoroute_semantic_decisions_total{mode,outcome}` metrics
  for local, cloud, and failed classifier observations.

### Changed

- Default semantic routing to non-enforcing `shadow` mode after external
  evaluation measured 44% enforced-route accuracy versus 73% for the
  compatible always-local baseline.
- Reuse reserved local capacity after shadow decisions and classifier failures
  so observations do not race the request's subsequent local admission.

### Fixed

- Restore the opt-in evidence gate for semantic enforcement and document its
  measured 760-1500 ms latency cost.

## [2.0.1] - 2026-07-26

### Fixed

- Restored task-aware `auto` routing: local model now makes a constrained local
  semantic decision before compatible automatic work is admitted for local
  inference.
- Route requests that need stronger intelligence to `openrouter/auto`, even
  when local capacity is healthy and idle.
- Fail invalid, timed-out, or unavailable semantic decisions safely to cloud
  without weakening explicit local or local-only privacy.

### Security

- Pin every third-party GitHub Action and the CI `cargo-audit` installer to
  reviewed versions, and default workflow token permissions to read-only
  repository contents.

## [2.0.0] - 2026-07-25

### Added

- Local-first OpenAI-compatible gateway for local model llama.cpp and OpenRouter.
- Deterministic `auto`, `local`, `cloud`, local-alias, and explicit
  `provider/model` routing intent.
- Exact llama.cpp health, free-slot, input-token, context, and local
  concurrency admission.
- OpenRouter Auto Beta policy injection with authoritative cost-quality and
  optional model-allowlist settings.
- Bearer authentication, bounded request/header sizes, rate limiting, and
  global/local/cloud concurrency ceilings.
- Opaque streaming proxying with pre-commit local-to-cloud fallback,
  cancellation-safe permits, safe response headers, and generation IDs.
- Local-only privacy enforcement through explicit local intent or
  `X-Octoroute-Privacy: local-only`.
- Liveness, aggregated readiness, bounded Prometheus metrics, and route
  diagnostics.

### Changed

- `model: auto` now chooses the local or cloud destination instead of a local
  size tier.
- Configuration now requires `config_version = 2` and environment-backed
  credentials.
- OpenRouter owns cloud model/provider selection; Octoroute owns only the
  local-versus-cloud boundary.
- The HTTP data path now preserves the original JSON schema and upstream body
  stream instead of reconstructing requests through an agent SDK.
- Immediate cloud routes now skip local feature inference, cloud request
  mutation consumes the parsed body, local serialization avoids cloning the
  request DOM, and stale llama.cpp health and slot probes run concurrently.
- CI now enforces the locked dependency graph, denied RustSec warnings,
  benchmark compilation, and current GitHub-hosted Action runtimes.
  (Superseded in v3: the benchmark job compiled nothing and is replaced by a
  `cargo-mutants` sweep.)
- Local agent instruction files are explicitly excluded from crate packages.

### Removed

- Fast, balanced, and deep tier names and configuration.
- Rule/LLM/hybrid tier classifiers and local endpoint load balancing.
- The legacy `POST /chat` endpoint.
- The `open-agent-sdk` production data path.

### Fixed

- Treat null output-token limits as unset during local context admission.
- Route unknown or malformed message content blocks to cloud instead of
  assuming text-only local compatibility.
- Preserve an allowlisted upstream `X-Request-Id` on committed responses.

## [1.0.0] - 2025-11-27

### Added

#### OpenAI-Compatible API (Major Feature)

- **Drop-in replacement for OpenAI clients**: Works with OpenAI SDK,
  LangChain, and any OpenAI-compatible tool
- **`POST /v1/chat/completions`**: Full OpenAI-compatible chat completions
  endpoint
  - Supports `model` field: `auto` (intelligent routing),
    `fast`/`balanced`/`deep` (tier routing), or specific endpoint names
  - Full SSE streaming support with `stream: true`
  - All sampling parameters: `temperature`, `max_tokens`, `top_p`,
    `presence_penalty`, `frequency_penalty`
  - Request validation with clear error messages
- **`GET /v1/models`**: List available models in OpenAI format
  - Shows routing tiers (`auto`, `fast`, `balanced`, `deep`) with `owned_by: "octoroute"`
  - Shows configured endpoints with `owned_by: "user"`
- **Streaming support**: Real-time token streaming via Server-Sent Events (SSE)
  - Proper chunk format with `delta` objects
  - `[DONE]` termination signal
  - Mid-stream error handling with error chunks
- **Shared query execution**: Refactored retry logic shared between legacy
  and OpenAI handlers

#### Testing

- 17 new integration tests for OpenAI endpoints (`tests/openai_*.rs`)
- Comprehensive validation boundary tests
- SSE streaming tests with chunk parsing

### Changed

- Legacy `/chat` endpoint now uses shared query execution logic
- Reduced code duplication (~450 lines → ~60 lines in chat.rs)
- Test count increased to 348+ tests across 51 integration test files

### Technical Details

- New `handlers/openai/` module with `types.rs`, `completions.rs`, `models.rs`,
  `streaming.rs`, `extractor.rs`
- New `shared/query.rs` for retry logic reuse
- Custom serde deserializers with validation for request types

---

## [0.1.1] - 2025-11-25

### Changed

- **TLS Backend**: Switched from native-tls (OpenSSL) to rustls for easier
  cross-compilation
- **CI/CD**: Added release workflow with pre-built binaries for Linux
  (x86_64, aarch64) and macOS (x86_64, aarch64)

### Fixed

- Cross-compilation for Linux ARM64 now works without manual OpenSSL configuration

---

## [0.1.0] - 2025-11-24

### Added

#### Core Features

- **Intelligent Multi-Model Routing**: Automatically route requests to the
  optimal model tier (Fast/8B, Balanced/30B, Deep/120B) based on task
  characteristics
- **Three Routing Strategies**:
  - `rule`: Fast pattern-based routing (<1ms latency)
  - `llm`: LLM-powered intelligent routing (~250ms latency)
  - `hybrid`: Rule-based with LLM fallback (recommended)
- **Multi-Endpoint Support**: Configure multiple endpoints per tier for load
  balancing and high availability
- **Priority-Based Selection**: Try higher-priority endpoints first, with
  weighted random selection within the same priority
- **Health Checking**: Background health monitoring with automatic endpoint recovery
  - Consecutive failure threshold (3 failures = unhealthy)
  - Immediate recovery on successful requests
  - 30-second health check interval

#### HTTP API

- `POST /chat`: Submit chat requests with intelligent routing
- `GET /health`: System health status with detailed subsystem reporting
- `GET /models`: List all model endpoints with health status
- `GET /metrics`: Prometheus metrics endpoint

#### Observability

- **Prometheus Metrics**:
  - `octoroute_requests_total{tier, strategy}`: Request counts
  - `octoroute_routing_duration_ms{strategy}`: Routing latency histogram
  - `octoroute_model_invocations_total{tier}`: Model invocations
  - `octoroute_health_tracking_failures_total{endpoint, error_type}`:
    Health tracking failures
  - `octoroute_metrics_recording_failures_total{operation}`:
    Metrics recording failures
  - `octoroute_background_health_task_failures_total`: Background task restarts
- **Structured Logging**: Human-readable logs via `tracing` with configurable
  log levels
- **Request Warnings**: Non-fatal issues surfaced in API responses

#### Configuration

- TOML-based configuration with comprehensive validation
- Per-tier timeout overrides
- Configurable router tier for LLM/hybrid strategies
- Weight and priority settings for load balancing

#### Reliability

- Retry logic with request-scoped endpoint exclusion (max 3 attempts)
- Exponential backoff between retries
- Graceful degradation when endpoints fail
- Background health task auto-restart (max 5 restarts)

#### Developer Experience

- Comprehensive test suite (235+ unit tests, 46 integration test files)
- Criterion benchmarks for routing performance
- justfile with 20+ development recipes
- Zero clippy warnings policy
- Pre-commit hooks for code quality

### Technical Details

- **Framework**: Axum 0.8 on Tokio async runtime
- **LLM SDK**: open-agent-sdk 0.6 for model invocation
- **Minimum Rust Version**: 1.90.0 (Edition 2024)
- **Dependencies**: Updated to latest stable versions
  - `toml` 0.9
  - `criterion` 0.7
  - `rand` 0.9

### Documentation

- Architecture guide with system diagrams
- Complete API reference with examples
- Configuration guide with validation error examples
- Observability guide with Grafana dashboard examples
- Development guide with TDD workflow
- Deployment guide (binary, systemd, Docker)

---

[Unreleased]: https://github.com/slb350/octoroute/compare/v4.2.3...HEAD
[4.2.3]: https://github.com/slb350/octoroute/compare/v4.2.2...v4.2.3
[4.2.2]: https://github.com/slb350/octoroute/compare/v4.2.1...v4.2.2
[4.2.1]: https://github.com/slb350/octoroute/compare/v4.2.0...v4.2.1
[4.2.0]: https://github.com/slb350/octoroute/compare/v4.1.0...v4.2.0
[4.1.0]: https://github.com/slb350/octoroute/compare/v4.0.0...v4.1.0
[4.0.0]: https://github.com/slb350/octoroute/compare/v3.1.1...v4.0.0
[3.1.1]: https://github.com/slb350/octoroute/compare/v3.1.0...v3.1.1
[3.1.0]: https://github.com/slb350/octoroute/compare/v3.0.8...v3.1.0
[3.0.8]: https://github.com/slb350/octoroute/compare/v3.0.7...v3.0.8
[3.0.7]: https://github.com/slb350/octoroute/compare/v3.0.6...v3.0.7
[3.0.6]: https://github.com/slb350/octoroute/compare/v3.0.5...v3.0.6
[3.0.5]: https://github.com/slb350/octoroute/compare/v3.0.4...v3.0.5
[3.0.4]: https://github.com/slb350/octoroute/compare/v3.0.3...v3.0.4
[3.0.3]: https://github.com/slb350/octoroute/compare/v3.0.2...v3.0.3
[3.0.2]: https://github.com/slb350/octoroute/compare/v3.0.1...v3.0.2
[3.0.1]: https://github.com/slb350/octoroute/compare/v3.0.0...v3.0.1
[3.0.0]: https://github.com/slb350/octoroute/compare/v2.2.2...v3.0.0
[2.2.2]: https://github.com/slb350/octoroute/compare/v2.2.1...v2.2.2
[2.2.1]: https://github.com/slb350/octoroute/compare/v2.2.0...v2.2.1
[2.2.0]: https://github.com/slb350/octoroute/releases/tag/v2.2.0
[2.1.2]: https://github.com/slb350/octoroute/releases/tag/v2.1.2
[2.1.1]: https://github.com/slb350/octoroute/releases/tag/v2.1.1
[2.1.0]: https://github.com/slb350/octoroute/releases/tag/v2.1.0
[2.0.1]: https://github.com/slb350/octoroute/releases/tag/v2.0.1
[2.0.0]: https://github.com/slb350/octoroute/releases/tag/v2.0.0
[1.0.0]: https://github.com/slb350/octoroute/releases/tag/v1.0.0
[0.1.1]: https://github.com/slb350/octoroute/releases/tag/v0.1.1
[0.1.0]: https://github.com/slb350/octoroute/releases/tag/v0.1.0
