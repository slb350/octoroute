//! Octoroute v4 session-, capacity-, and quota-aware inference fabric.

mod anthropic;
mod bounded_response;
mod codex;
mod config;
mod http;
mod http_support;
mod local_pool;
mod metrics;
mod net_guard;
mod policy;
mod process_group;
mod provider;
mod queue;
mod quota;
mod resource_group;
mod service;
mod state;
mod time_util;
mod transport;
mod unknown_types;
mod usage_tap;

// Exactly `#[cfg(test)]`: cargo-mutants treats only that literal gate as test
// scaffolding, so a compound one leaves the helpers below mutated and reported
// as production survivors. The Unix bound lives inside the module.
#[cfg(test)]
mod quota_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod usage_tap_tests;

pub use config::{
    ClientConfig, ContextAdmissionMode, FABRIC_CONFIG_VERSION, FabricConfig, FabricConfigError,
    FabricObservabilityConfig, FabricServerConfig, FallbackTrigger, LocalCapability,
    LocalMemberConfig, LocalPoolConfig, LocalProbeMode, OpenRouterCostTier, PinPolicy,
    PoolStrategy, ProviderConfig, ProviderCredentialConfig, ProviderKind, ProviderProfile,
    ProviderProtocol, ProviderQuotaConfig, ProviderRuntimeConfig, QuotaSqueezeStep,
    QuotaStalePolicy, QuotaWindowConfig, ReasoningEffort, RoutePrivacy, RouteTarget, RouteTier,
    TierStrategy, VirtualRoute,
};
pub use http::{fabric_gateway_app, fabric_gateway_app_from_arc};
pub use local_pool::{
    LlamaCppPool, LlamaCppPoolBuildError, LocalPool, LocalPoolBuildError, PoolAdmissionOutcome,
    PoolAdmissionState, PoolLease,
};
pub use net_guard::{IpCidr, IpCidrParseError, LocalClientBuildError, LocalIpPolicy};
pub(crate) use policy::is_bounded_identifier;
pub use policy::{
    FabricRouteError, PrivacyDirective, PrivacyDirectiveError, RequestDirectives,
    RequestDirectivesError, RoutePlan,
};
pub use provider::{
    ProviderAdmissionOutcome, ProviderAdmissionState, ProviderLease, ProviderRegistry,
    ProviderRegistryBuildError, ProviderRequestError,
};
pub use queue::RoutePriority;
pub use resource_group::ResourceGroupConfig;
pub use service::{
    FabricGatewayService, FabricGatewayServiceBuildError, FabricReadiness, OfflineCheckSummary,
    ReloadError, check_config_offline,
};
pub use state::{StateStore, StateStoreError};
pub use transport::{
    FabricTransport, FabricTransportError, FabricUpstreamTransport, PreparedUpstreamResponse,
};

#[cfg(test)]
mod local_pool_admission_tests;
#[cfg(test)]
mod local_pool_probe_tests;
#[cfg(test)]
mod local_pool_selection_tests;
#[cfg(test)]
mod local_pool_tests;
#[cfg(test)]
mod service_tests;
#[cfg(test)]
mod transport_tests;
