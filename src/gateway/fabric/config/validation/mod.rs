//! Raw v4 TOML shapes and server/root configuration validation.

mod fields;
mod pools;
mod targets;

#[cfg(test)]
mod tests;

pub(super) use fields::{invalid, safe_parse_error, validate_name};
use fields::{validate_cidr, validate_log_level, validate_path_string, validate_positive_range};
use pools::{validate_local_pools, validate_resource_groups};
use targets::{validate_clients, validate_providers, validate_routes};

use super::{
    ContextAdmissionMode, FABRIC_CONFIG_VERSION, FabricConfig, FabricConfigError,
    FabricObservabilityConfig, FabricServerConfig, FallbackTrigger, LocalCapability,
    LocalProbeMode, OpenRouterCostTier, PinPolicy, PoolStrategy, ProviderKind, ProviderProfile,
    ProviderProtocol, QuotaStalePolicy, ReasoningEffort, RoutePrivacy, TierStrategy,
};
use crate::gateway::{
    auth::ClientRole,
    fabric::{net_guard::LocalIpPolicy, queue::RoutePriority},
};
use serde::Deserialize;
use std::{collections::BTreeSet, net::IpAddr};

pub(super) const DEFAULT_SERVER_MAX_REQUEST_BYTES: usize = 8_388_608;
pub(super) const DEFAULT_SERVER_REQUEST_BODY_TIMEOUT_MS: u64 = 30_000;
pub(super) const DEFAULT_SERVER_MAX_HEADER_BYTES: usize = 32_768;
pub(super) const DEFAULT_SERVER_MAX_IN_FLIGHT: usize = 64;
pub(super) const DEFAULT_SERVER_REQUESTS_PER_MINUTE: u32 = 120;
pub(super) const DEFAULT_STATE_DB: &str = "octoroute-state.sqlite";
pub(super) const DEFAULT_USAGE_RETENTION_DAYS: u32 = 30;
pub(super) const MAX_USAGE_RETENTION_DAYS: u32 = 3_650;
pub(super) const DEFAULT_LEASE_TTL_S: u64 = 1_800;
pub(super) const MIN_LEASE_TTL_S: u64 = 10;
pub(super) const MAX_LEASE_TTL_S: u64 = 86_400;
pub(super) const DEFAULT_MEMBER_MAX_IN_FLIGHT: usize = 1;
pub(super) const DEFAULT_PROVIDER_MAX_IN_FLIGHT: usize = 1;
pub(super) const DEFAULT_QUEUE_TIMEOUT_MS: u64 = 0;
pub(super) const MAX_QUEUE_TIMEOUT_MS: u64 = 300_000;
pub(super) const DEFAULT_MAX_QUEUE_DEPTH: usize = 64;
pub(super) const MAX_QUEUE_DEPTH: usize = 10_000;
pub(super) const MAX_REQUEST_BYTES: usize = 67_108_864;
pub(super) const MAX_SERVER_REQUEST_BODY_TIMEOUT_MS: u64 = 300_000;
pub(super) const MAX_HEADER_BYTES: usize = 1_048_576;
pub(super) const MAX_CONCURRENCY: usize = 10_000;
pub(super) const MAX_REQUESTS_PER_MINUTE: u32 = 1_000_000;
pub(super) const DEFAULT_CONTEXT_SAFETY_TOKENS: u32 = 2_048;
pub(super) const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 16_384;
pub(super) const DEFAULT_UPSTREAM_TIMEOUT_MS: u64 = 1_800_000;
pub(super) const DEFAULT_TOKEN_COUNT_TIMEOUT_MS: u64 = 15_000;
pub(super) const MAX_TOKEN_COUNT_TIMEOUT_MS: u64 = 120_000;
pub(super) const DEFAULT_PROVIDER_TIMEOUT_MS: u64 = 1_800_000;
pub(super) const DEFAULT_PROVIDER_READINESS_TTL_MS: u64 = 30_000;
pub(super) const DEFAULT_PROVIDER_READINESS_TIMEOUT_MS: u64 = 30_000;
pub(super) const MAX_PROVIDER_READINESS_TTL_MS: u64 = 3_600_000;
pub(super) const MAX_PROVIDER_READINESS_TIMEOUT_MS: u64 = 300_000;
pub(super) const MAX_UPSTREAM_TIMEOUT_MS: u64 = 3_600_000;
pub(super) const DEFAULT_QUOTA_POLL_INTERVAL_S: u64 = 300;
pub(super) const MIN_QUOTA_POLL_INTERVAL_S: u64 = 10;
pub(super) const MAX_QUOTA_POLL_INTERVAL_S: u64 = 86_400;
pub(super) const DEFAULT_QUOTA_STALE_AFTER_S: u64 = 1_800;
pub(super) const MIN_QUOTA_STALE_AFTER_S: u64 = 30;
pub(super) const MAX_QUOTA_STALE_AFTER_S: u64 = 604_800;
pub(super) const MAX_COMMAND_ARGUMENTS: usize = 32;
pub(super) const MAX_COMMAND_ARGUMENT_BYTES: usize = 4_096;
pub(super) const MAX_COMMAND_BYTES: usize = 16_384;
pub(super) const MAX_MODEL_BYTES: usize = 512;
pub(super) const MAX_ENV_NAME_BYTES: usize = 128;
pub(super) const DEFAULT_PRIORITY: u16 = 100;
pub(super) const DEFAULT_CODEX_EXECUTABLE: &str = "codex";
pub(super) const DEFAULT_LOG_LEVEL: &str = "info";
pub(super) const DEFAULT_FALLBACK_TRIGGERS: [FallbackTrigger; 7] = [
    FallbackTrigger::Busy,
    FallbackTrigger::Unhealthy,
    FallbackTrigger::ContextOverflow,
    FallbackTrigger::Incompatible,
    FallbackTrigger::RateLimited,
    FallbackTrigger::PrecommitFailure,
    FallbackTrigger::BudgetExhausted,
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawFabricConfig {
    config_version: i64,
    server: RawServerConfig,
    fabric: RawInferenceFabric,
    routing: RawRoutingConfig,
    #[serde(default)]
    observability: RawObservabilityConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServerConfig {
    host: String,
    port: u16,
    #[serde(default)]
    clients: Vec<RawClientConfig>,
    #[serde(default)]
    max_request_bytes: Option<usize>,
    #[serde(default)]
    request_body_timeout_ms: Option<u64>,
    #[serde(default)]
    max_header_bytes: Option<usize>,
    #[serde(default)]
    max_in_flight: Option<usize>,
    #[serde(default)]
    requests_per_minute: Option<u32>,
    #[serde(default)]
    state_db: Option<String>,
    #[serde(default)]
    usage_retention_days: Option<u32>,
    #[serde(default)]
    default_lease_ttl_s: Option<u64>,
    #[serde(default)]
    trusted_local_cidrs: Vec<String>,
    #[serde(default)]
    local_ca_cert_path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawClientConfig {
    pub(super) name: String,
    pub(super) api_key_env: String,
    pub(super) role: ClientRole,
    #[serde(default)]
    pub(super) allowed_routes: Option<Vec<String>>,
    #[serde(default)]
    pub(super) privacy: Option<RoutePrivacy>,
    #[serde(default)]
    pub(super) requests_per_minute: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInferenceFabric {
    #[serde(default)]
    resource_groups: Vec<RawResourceGroupConfig>,
    #[serde(default)]
    local_pools: Vec<RawLocalPoolConfig>,
    #[serde(default)]
    providers: Vec<RawProviderConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawResourceGroupConfig {
    pub(super) name: String,
    #[serde(default)]
    pub(super) max_in_flight: Option<usize>,
    #[serde(default)]
    pub(super) max_active_sessions: Option<usize>,
    #[serde(default)]
    pub(super) max_queue_depth: Option<usize>,
    #[serde(default)]
    pub(super) prefer_loaded_model: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawLocalPoolConfig {
    pub(super) name: String,
    #[serde(default)]
    pub(super) enabled: Option<bool>,
    #[serde(default)]
    pub(super) probe_mode: LocalProbeMode,
    #[serde(default)]
    pub(super) health_path: Option<String>,
    #[serde(default)]
    pub(super) status_path: Option<String>,
    #[serde(default)]
    pub(super) context_admission: Option<ContextAdmissionMode>,
    pub(super) model: String,
    pub(super) model_revision: String,
    pub(super) context_window: u32,
    #[serde(default)]
    pub(super) context_safety_tokens: Option<u32>,
    #[serde(default)]
    pub(super) default_max_output_tokens: Option<u32>,
    #[serde(default)]
    pub(super) timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) token_count_timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) first_byte_timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) queue_timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) max_queue_depth: Option<usize>,
    pub(super) capabilities: BTreeSet<LocalCapability>,
    #[serde(default)]
    pub(super) strategy: PoolStrategy,
    #[serde(default)]
    pub(super) default_reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub(super) members: Vec<RawLocalMemberConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawLocalMemberConfig {
    pub(super) name: String,
    #[serde(default)]
    pub(super) enabled: Option<bool>,
    pub(super) base_url: String,
    pub(super) api_key_env: Option<String>,
    #[serde(default)]
    pub(super) resource_group: Option<String>,
    #[serde(default)]
    pub(super) max_in_flight: Option<usize>,
    #[serde(default)]
    pub(super) max_active_sessions: Option<usize>,
    #[serde(default)]
    pub(super) priority: Option<u16>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawQuotaSqueezeStep {
    pub(super) before_reset_hours: f64,
    pub(super) admit_cap_pct: f64,
    #[serde(default)]
    pub(super) hard_cap_pct: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawQuotaWindowConfig {
    pub(super) name: String,
    pub(super) admit_cap_pct: f64,
    #[serde(default)]
    pub(super) hard_cap_pct: Option<f64>,
    #[serde(default)]
    pub(super) squeeze: Vec<RawQuotaSqueezeStep>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawProviderConfig {
    pub(super) name: String,
    #[serde(default)]
    pub(super) enabled: Option<bool>,
    pub(super) kind: ProviderKind,
    pub(super) endpoint: Option<String>,
    pub(super) protocol: Option<ProviderProtocol>,
    pub(super) model: String,
    pub(super) api_key_env: Option<String>,
    pub(super) api_key_command: Option<Vec<String>>,
    #[serde(default)]
    pub(super) max_in_flight: Option<usize>,
    #[serde(default)]
    pub(super) max_active_sessions: Option<usize>,
    #[serde(default)]
    pub(super) timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) first_byte_timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) queue_timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) max_queue_depth: Option<usize>,
    #[serde(default)]
    pub(super) readiness_ttl_ms: Option<u64>,
    #[serde(default)]
    pub(super) readiness_timeout_ms: Option<u64>,
    pub(super) reasoning_effort: Option<ReasoningEffort>,
    pub(super) temperature: Option<f64>,
    pub(super) max_tokens: Option<u32>,
    #[serde(default)]
    pub(super) profile: ProviderProfile,
    #[serde(default)]
    pub(super) cost_tier: Option<OpenRouterCostTier>,
    pub(super) executable: Option<String>,
    #[serde(default)]
    pub(super) quota_command: Option<Vec<String>>,
    #[serde(default)]
    pub(super) quota_poll_interval_s: Option<u64>,
    #[serde(default)]
    pub(super) quota_stale_after_s: Option<u64>,
    #[serde(default)]
    pub(super) on_stale: QuotaStalePolicy,
    #[serde(default)]
    pub(super) windows: Vec<RawQuotaWindowConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRoutingConfig {
    default_model: String,
    #[serde(default)]
    routes: Vec<RawVirtualRoute>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawRouteTier {
    #[serde(default)]
    pub(super) strategy: TierStrategy,
    pub(super) targets: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawVirtualRoute {
    pub(super) model: String,
    pub(super) privacy: RoutePrivacy,
    #[serde(default)]
    pub(super) tiers: Vec<RawRouteTier>,
    #[serde(default)]
    pub(super) pin_policy: PinPolicy,
    #[serde(default)]
    pub(super) require_lease: bool,
    #[serde(default)]
    pub(super) priority: RoutePriority,
    #[serde(default)]
    pub(super) queue_timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) default_reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub(super) fallback_on: Option<BTreeSet<FallbackTrigger>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawObservabilityConfig {
    #[serde(default)]
    log_level: Option<String>,
}

impl RawFabricConfig {
    pub(super) fn validate(self) -> Result<FabricConfig, FabricConfigError> {
        if self.config_version != FABRIC_CONFIG_VERSION {
            return Err(FabricConfigError::UnsupportedVersion(self.config_version));
        }

        let (mut server, raw_clients) = self.server.validate_base()?;
        let local_policy = LocalIpPolicy::new(server.trusted_local_cidrs.clone());
        let resource_groups = validate_resource_groups(self.fabric.resource_groups)?;
        let local_pools =
            validate_local_pools(self.fabric.local_pools, &resource_groups, &local_policy)?;
        let providers = validate_providers(self.fabric.providers)?;
        let routes = validate_routes(self.routing.routes, &local_pools, &providers)?;
        validate_name("routing.default_model", &self.routing.default_model)?;
        if !routes.contains_key(&self.routing.default_model) {
            return Err(invalid(
                "routing.default_model",
                "must reference a configured virtual route",
            ));
        }
        server.clients = validate_clients(raw_clients, &routes)?;

        let log_level = self
            .observability
            .log_level
            .unwrap_or_else(|| DEFAULT_LOG_LEVEL.to_string());
        validate_log_level(&log_level)?;

        Ok(FabricConfig {
            server,
            resource_groups,
            local_pools,
            providers,
            routes,
            default_model: self.routing.default_model,
            observability: FabricObservabilityConfig { log_level },
        })
    }
}

impl RawServerConfig {
    fn validate_base(
        self,
    ) -> Result<(FabricServerConfig, Vec<RawClientConfig>), FabricConfigError> {
        let host = self
            .host
            .parse::<IpAddr>()
            .map_err(|_| invalid("server.host", "must be an IP address"))?;
        if self.port == 0 {
            return Err(invalid("server.port", "must be greater than zero"));
        }
        let max_request_bytes = self
            .max_request_bytes
            .unwrap_or(DEFAULT_SERVER_MAX_REQUEST_BYTES);
        let request_body_timeout_ms = self
            .request_body_timeout_ms
            .unwrap_or(DEFAULT_SERVER_REQUEST_BODY_TIMEOUT_MS);
        let max_header_bytes = self
            .max_header_bytes
            .unwrap_or(DEFAULT_SERVER_MAX_HEADER_BYTES);
        let max_in_flight = self.max_in_flight.unwrap_or(DEFAULT_SERVER_MAX_IN_FLIGHT);
        let requests_per_minute = self
            .requests_per_minute
            .unwrap_or(DEFAULT_SERVER_REQUESTS_PER_MINUTE);
        let state_db = self
            .state_db
            .unwrap_or_else(|| DEFAULT_STATE_DB.to_string());
        let usage_retention_days = self
            .usage_retention_days
            .unwrap_or(DEFAULT_USAGE_RETENTION_DAYS);
        let default_lease_ttl_s = self.default_lease_ttl_s.unwrap_or(DEFAULT_LEASE_TTL_S);

        validate_positive_range(
            "server.max_request_bytes",
            max_request_bytes,
            MAX_REQUEST_BYTES,
        )?;
        validate_positive_range(
            "server.request_body_timeout_ms",
            request_body_timeout_ms,
            MAX_SERVER_REQUEST_BODY_TIMEOUT_MS,
        )?;
        validate_positive_range(
            "server.max_header_bytes",
            max_header_bytes,
            MAX_HEADER_BYTES,
        )?;
        validate_positive_range("server.max_in_flight", max_in_flight, MAX_CONCURRENCY)?;
        validate_positive_range(
            "server.requests_per_minute",
            requests_per_minute,
            MAX_REQUESTS_PER_MINUTE,
        )?;
        validate_path_string("server.state_db", &state_db)?;
        validate_positive_range(
            "server.usage_retention_days",
            usage_retention_days,
            MAX_USAGE_RETENTION_DAYS,
        )?;
        if !(MIN_LEASE_TTL_S..=MAX_LEASE_TTL_S).contains(&default_lease_ttl_s) {
            return Err(invalid(
                "server.default_lease_ttl_s",
                format!("must be between {MIN_LEASE_TTL_S} and {MAX_LEASE_TTL_S}"),
            ));
        }

        let mut trusted_local_cidrs = Vec::with_capacity(self.trusted_local_cidrs.len());
        for raw_cidr in &self.trusted_local_cidrs {
            trusted_local_cidrs.push(validate_cidr("server.trusted_local_cidrs", raw_cidr)?);
        }
        if let Some(ca_path) = self.local_ca_cert_path.as_deref() {
            validate_path_string("server.local_ca_cert_path", ca_path)?;
        }

        Ok((
            FabricServerConfig {
                host,
                port: self.port,
                clients: Vec::new(),
                max_request_bytes,
                request_body_timeout_ms,
                max_header_bytes,
                max_in_flight,
                requests_per_minute,
                state_db,
                usage_retention_days,
                default_lease_ttl_s,
                trusted_local_cidrs,
                local_ca_cert_path: self.local_ca_cert_path,
            },
            self.clients,
        ))
    }
}
