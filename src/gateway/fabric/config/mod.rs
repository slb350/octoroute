//! Validated static configuration for the v4 inference fabric.

use super::{
    net_guard::{IpCidr, LocalIpPolicy},
    queue::RoutePriority,
    resource_group::ResourceGroupConfig,
};
use crate::gateway::auth::ClientRole;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    str::FromStr,
};
use thiserror::Error;

/// The only configuration version accepted by this parser.
pub const FABRIC_CONFIG_VERSION: i64 = 4;

/// Capabilities which may be admitted to a local inference pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalCapability {
    Chat,
    #[serde(rename = "messages")]
    Messages,
    Stream,
    Tools,
    StructuredOutput,
    ImageInput,
    AudioInput,
    VideoInput,
    Reasoning,
}

/// Fully validated v4 inference-fabric configuration.
#[derive(Debug, Clone)]
pub struct FabricConfig {
    /// Listener, state database, local trust CIDRs, and scoped client keys.
    pub server: FabricServerConfig,
    /// Shared hardware concurrency/lane groups keyed by stable name.
    pub resource_groups: BTreeMap<String, ResourceGroupConfig>,
    /// Local inference pools keyed by stable name.
    pub local_pools: BTreeMap<String, LocalPoolConfig>,
    /// Cloud, CLI, and external-managed providers keyed by stable name.
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Virtual-model routes keyed by the OpenAI/Anthropic `model` value.
    pub routes: BTreeMap<String, VirtualRoute>,
    /// Route used when a caller requests `model: auto`.
    pub default_model: String,
    /// Logging settings retained for the runtime.
    pub observability: FabricObservabilityConfig,
}

impl FabricConfig {
    /// Parse and validate a complete v4 configuration document.
    pub fn from_toml(input: &str) -> Result<Self, FabricConfigError> {
        let raw: RawFabricConfig =
            toml::from_str(input).map_err(|error| safe_parse_error(input, error))?;
        raw.validate()
    }

    /// Build the connect-time local IP policy derived from `server.trusted_local_cidrs`.
    pub fn local_ip_policy(&self) -> LocalIpPolicy {
        LocalIpPolicy::new(self.server.trusted_local_cidrs.clone())
    }
}

/// Validated static client credential configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    pub name: String,
    pub api_key_env: String,
    pub role: ClientRole,
    pub allowed_routes: Option<BTreeSet<String>>,
    pub force_local_only: bool,
    pub requests_per_minute: Option<u32>,
}

/// Validated inbound server settings shared across routes.
#[derive(Debug, Clone)]
pub struct FabricServerConfig {
    pub host: IpAddr,
    pub port: u16,
    pub clients: Vec<ClientConfig>,
    pub max_request_bytes: usize,
    pub request_body_timeout_ms: u64,
    pub max_header_bytes: usize,
    pub max_in_flight: usize,
    pub requests_per_minute: u32,
    pub state_db: String,
    pub usage_retention_days: u32,
    pub default_lease_ttl_s: u64,
    pub trusted_local_cidrs: Vec<IpCidr>,
    pub local_ca_cert_path: Option<String>,
}

/// Logging settings for the runtime.
#[derive(Debug, Clone)]
pub struct FabricObservabilityConfig {
    pub log_level: String,
}

/// Local server probing protocol.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalProbeMode {
    /// Strict llama.cpp probes: `/health`, `/slots?fail_on_no_slot=1`, `/v1/chat/completions/input_tokens`.
    #[default]
    LlamaCpp,
    /// Strata local server: `/health`, optional `/v1/status`, OpenAI chat completions.
    Strata,
    /// oMLX local server: `/health`, optional `/v1/status`, OpenAI chat completions.
    Omlx,
    /// Generic OpenAI-compatible local server (`/v1/models` or custom health path).
    OpenAiCompatible,
}

impl LocalProbeMode {
    /// Whether this probe mode checks an optional generic `/v1/status` endpoint by default.
    pub const fn uses_generic_status(self) -> bool {
        matches!(self, Self::Strata | Self::Omlx)
    }
}

/// How local context windows are checked before dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextAdmissionMode {
    /// Exact tokenization via llama.cpp `/v1/chat/completions/input_tokens`.
    Exact,
    /// Conservative UTF-8 byte-ratio estimate (`ceil(bytes / 3) + output + safety`).
    Estimate,
    /// Skip pre-dispatch input token estimation (still checks output + safety < window).
    Skip,
}

/// A pool of equivalent local inference servers.
#[derive(Debug, Clone)]
pub struct LocalPoolConfig {
    pub name: String,
    pub enabled: bool,
    pub probe_mode: LocalProbeMode,
    pub health_path: String,
    pub status_path: Option<String>,
    pub context_admission: ContextAdmissionMode,
    pub model: String,
    pub model_revision: String,
    pub context_window: u32,
    pub context_safety_tokens: u32,
    pub default_max_output_tokens: u32,
    pub timeout_ms: u64,
    pub token_count_timeout_ms: u64,
    pub first_byte_timeout_ms: Option<u64>,
    pub queue_timeout_ms: u64,
    pub max_queue_depth: usize,
    pub capabilities: BTreeSet<LocalCapability>,
    pub strategy: PoolStrategy,
    pub default_reasoning_effort: ReasoningEffort,
    pub members: Vec<LocalMemberConfig>,
}

impl LocalPoolConfig {
    /// Aggregate maximum concurrent pinned lanes across all enabled members.
    pub fn total_max_active_sessions(&self) -> usize {
        self.members
            .iter()
            .filter(|m| m.enabled)
            .map(|m| m.max_active_sessions)
            .sum::<usize>()
            .max(1)
    }
}

/// One independently admitted local inference endpoint.
#[derive(Debug, Clone)]
pub struct LocalMemberConfig {
    pub name: String,
    pub enabled: bool,
    pub base_url: Url,
    pub api_key_env: Option<String>,
    pub resource_group: Option<String>,
    pub max_in_flight: usize,
    pub max_active_sessions: usize,
    pub priority: u16,
}

/// Legacy selection strategy for a local pool (retained as a no-op for `config_version = 4` compatibility).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolStrategy {
    /// Prefer the member with the fewest active requests, rotating ties.
    #[default]
    LeastLoaded,
}

/// Behavior when a provider's quota snapshot is missing or older than `stale_after_s`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaStalePolicy {
    /// Keep admitting traffic while marking readiness `degraded` and incrementing the stale gauge.
    #[default]
    FailOpen,
    /// Refuse new admissions until a fresh quota snapshot arrives.
    FailClosed,
}

/// Time-before-reset cap relaxation step.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaSqueezeStep {
    pub before_reset_hours: f64,
    pub admit_cap_pct: f64,
    pub hard_cap_pct: f64,
}

/// Budget policy for one named subscription quota window (e.g., `5h`, `weekly`).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaWindowConfig {
    pub name: String,
    pub admit_cap_pct: f64,
    pub hard_cap_pct: f64,
    pub squeeze: Vec<QuotaSqueezeStep>,
}

/// Quota polling, staleness, and cap settings for one provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderQuotaConfig {
    pub command: Option<Vec<String>>,
    pub poll_interval_s: u64,
    pub stale_after_s: u64,
    pub on_stale: QuotaStalePolicy,
    pub windows: Vec<QuotaWindowConfig>,
}

impl Default for ProviderQuotaConfig {
    fn default() -> Self {
        Self {
            command: None,
            poll_interval_s: validation::DEFAULT_QUOTA_POLL_INTERVAL_S,
            stale_after_s: validation::DEFAULT_QUOTA_STALE_AFTER_S,
            on_stale: QuotaStalePolicy::FailOpen,
            windows: Vec::new(),
        }
    }
}

/// A cloud API, locally installed subscription CLI, or tracked external CLI lane.
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub name: String,
    pub enabled: bool,
    pub runtime: ProviderRuntimeConfig,
    pub model: String,
    pub max_in_flight: usize,
    pub max_active_sessions: usize,
    pub timeout_ms: u64,
    pub first_byte_timeout_ms: Option<u64>,
    pub queue_timeout_ms: u64,
    pub max_queue_depth: usize,
    pub readiness_ttl_ms: u64,
    pub readiness_timeout_ms: u64,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    pub profile: ProviderProfile,
    pub cost_tier: Option<OpenRouterCostTier>,
    pub quota: ProviderQuotaConfig,
}

/// Cost tier hint for an `open_router_auto` provider.
///
/// OpenRouter's Auto Router guide documents `low`, `medium`, and `high` and
/// says `max` is still accepted but routes as `high`; its API reference still
/// lists `max` as the `[80, 100]` cost-percentile band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenRouterCostTier {
    Low,
    Medium,
    High,
    Max,
}

impl OpenRouterCostTier {
    /// Wire-format string representation of this cost tier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }
}

/// The runtime-specific half of a provider, as the validator enforces it.
#[derive(Debug, Clone)]
pub enum ProviderRuntimeConfig {
    /// An HTTP API reached over one of the supported wire protocols.
    Http {
        endpoint: Url,
        protocol: ProviderProtocol,
        credential: ProviderCredentialConfig,
    },
    /// A locally installed, subscription-backed Codex CLI (one-shot headless tasks).
    CodexCli { executable: String },
    /// A non-proxied native CLI lane tracked for leases, quotas, and placement.
    ExternalManaged,
}

impl ProviderRuntimeConfig {
    pub const fn kind(&self) -> ProviderKind {
        match self {
            Self::Http { .. } => ProviderKind::Http,
            Self::CodexCli { .. } => ProviderKind::CodexCli,
            Self::ExternalManaged => ProviderKind::ExternalManaged,
        }
    }
}

/// Where a provider's credential comes from. Exactly one source, never both.
#[derive(Debug, Clone)]
pub enum ProviderCredentialConfig {
    Environment(String),
    Command(Vec<String>),
}

/// Concrete execution path for a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Http,
    CodexCli,
    ExternalManaged,
}

/// HTTP wire protocol used by a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    OpenAi,
    OpenAiResponses,
    Anthropic,
}

impl ProviderProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "open_ai",
            Self::OpenAiResponses => "open_ai_responses",
            Self::Anthropic => "anthropic",
        }
    }
}

/// Request-shaping profile applied by the provider adapter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProfile {
    #[default]
    Passthrough,
    OpenRouterAuto,
    /// OpenCode Go requires a stable per-conversation `x-opencode-session` header.
    #[serde(rename = "opencode_go")]
    OpenCodeGo,
}

/// Supported reasoning settings exposed by configured backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    Xhigh,
}

impl ReasoningEffort {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }
}

/// Privacy contract attached to a virtual-model route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutePrivacy {
    LocalOnly,
    CloudAllowed,
    CloudOnly,
}

impl RoutePrivacy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalOnly => "local_only",
            Self::CloudAllowed => "cloud_allowed",
            Self::CloudOnly => "cloud_only",
        }
    }
}

/// Deterministic target ordering strategy within one route tier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TierStrategy {
    /// Try targets strictly in configured order.
    #[default]
    Ordered,
    /// Prefer the eligible target with the highest effective quota headroom (`cap - used`).
    MostHeadroom,
    /// Prefer plans whose unused quota expires soonest (`headroom / hours_until_reset`).
    SoonestResetHeadroom,
    /// Spread active sessions evenly across equivalent plans/pools.
    LeastLanes,
}

/// One ordered tier inside a virtual route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteTier {
    pub strategy: TierStrategy,
    pub targets: Vec<RouteTarget>,
}

/// Mid-session target switching policy for pinned sessions/leases.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PinPolicy {
    /// Never switch provider, pool, or replica after Turn 1 / lease creation.
    #[default]
    Strict,
    /// Allow failover only to another identical-revision member of the same local pool.
    SameModelReplica,
    /// Allow mid-session fallback solely when a local pool hits `context_overflow`.
    AllowContextEscalation,
}

/// A validated virtual model and its tiered target chain.
#[derive(Debug, Clone)]
pub struct VirtualRoute {
    pub model: String,
    pub privacy: RoutePrivacy,
    pub tiers: Vec<RouteTier>,
    pub pin_policy: PinPolicy,
    pub require_lease: bool,
    pub priority: RoutePriority,
    pub queue_timeout_ms: Option<u64>,
    pub default_reasoning_effort: ReasoningEffort,
    pub fallback_on: BTreeSet<FallbackTrigger>,
}

impl VirtualRoute {
    /// Iterate over every configured target across tiers in declaration order.
    pub fn all_targets(&self) -> impl Iterator<Item = &RouteTarget> {
        self.tiers.iter().flat_map(|tier| tier.targets.iter())
    }

    /// Replace tiers with ordered local-then-provider tiers matching `targets`.
    pub fn set_ordered_targets(&mut self, targets: Vec<RouteTarget>) {
        let mut local = Vec::new();
        let mut providers = Vec::new();
        for target in targets {
            match target {
                RouteTarget::LocalPool(_) => local.push(target),
                RouteTarget::Provider(_) => providers.push(target),
            }
        }
        self.tiers.clear();
        if !local.is_empty() {
            self.tiers.push(RouteTier {
                strategy: TierStrategy::Ordered,
                targets: local,
            });
        }
        if !providers.is_empty() {
            self.tiers.push(RouteTier {
                strategy: TierStrategy::Ordered,
                targets: providers,
            });
        }
    }
}

/// One target in a virtual-model tier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum RouteTarget {
    LocalPool(String),
    Provider(String),
}

impl RouteTarget {
    pub fn key(&self) -> String {
        match self {
            Self::LocalPool(name) => format!("pool:{name}"),
            Self::Provider(name) => format!("provider:{name}"),
        }
    }
}

impl FromStr for RouteTarget {
    type Err = FabricConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        const EXPECTED: &str = "must use `pool:<name>` or `provider:<name>`";
        let (kind, name) = value
            .split_once(':')
            .ok_or_else(|| invalid("routing.routes.tiers.targets", EXPECTED))?;
        validate_name("routing.routes.tiers.targets", name)?;
        match kind {
            "pool" => Ok(Self::LocalPool(name.to_string())),
            "provider" => Ok(Self::Provider(name.to_string())),
            _ => Err(invalid("routing.routes.tiers.targets", EXPECTED)),
        }
    }
}

/// Conditions under which a route may continue to its next eligible target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackTrigger {
    Busy,
    Unhealthy,
    ContextOverflow,
    Incompatible,
    RateLimited,
    PrecommitFailure,
    BudgetExhausted,
    /// Excluded from default fallback so an expired key never silently bills another provider.
    Unauthenticated,
}

/// Safe static v4 configuration failures.
#[derive(Debug, Error)]
pub enum FabricConfigError {
    #[error("invalid v4 TOML at line {line}, column {column}; values omitted")]
    Parse { line: usize, column: usize },
    #[error("unsupported Octoroute config version {0}; expected 4")]
    UnsupportedVersion(i64),
    #[error("invalid `{field}`: {message}")]
    Invalid { field: String, message: String },
}

mod validation;

#[cfg(test)]
mod tests;

use validation::{RawFabricConfig, invalid, safe_parse_error, validate_name};
