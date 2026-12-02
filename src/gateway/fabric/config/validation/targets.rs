//! Provider, quota-window, route-tier, and scoped-client validators.

use super::fields::{
    invalid, validate_command, validate_env_name, validate_executable, validate_first_byte_timeout,
    validate_model, validate_name, validate_percentage, validate_positive_range, validate_u64_max,
    validate_url, validate_usize_max,
};
use super::{
    DEFAULT_CODEX_EXECUTABLE, DEFAULT_FALLBACK_TRIGGERS, DEFAULT_MAX_QUEUE_DEPTH,
    DEFAULT_PROVIDER_MAX_IN_FLIGHT, DEFAULT_PROVIDER_READINESS_TIMEOUT_MS,
    DEFAULT_PROVIDER_READINESS_TTL_MS, DEFAULT_PROVIDER_TIMEOUT_MS, DEFAULT_QUEUE_TIMEOUT_MS,
    DEFAULT_QUOTA_POLL_INTERVAL_S, DEFAULT_QUOTA_STALE_AFTER_S, MAX_CONCURRENCY,
    MAX_PROVIDER_READINESS_TIMEOUT_MS, MAX_PROVIDER_READINESS_TTL_MS, MAX_QUEUE_DEPTH,
    MAX_QUEUE_TIMEOUT_MS, MAX_QUOTA_POLL_INTERVAL_S, MAX_QUOTA_STALE_AFTER_S,
    MAX_REQUESTS_PER_MINUTE, MAX_UPSTREAM_TIMEOUT_MS, MIN_QUOTA_POLL_INTERVAL_S,
    MIN_QUOTA_STALE_AFTER_S, RawClientConfig, RawProviderConfig, RawQuotaWindowConfig,
    RawVirtualRoute,
};
use crate::gateway::fabric::{
    ClientConfig, FabricConfigError, LocalPoolConfig, ProviderConfig, ProviderCredentialConfig,
    ProviderKind, ProviderProfile, ProviderProtocol, ProviderQuotaConfig, ProviderRuntimeConfig,
    QuotaSqueezeStep, QuotaWindowConfig, ReasoningEffort, RoutePrivacy, RouteTarget, RouteTier,
    VirtualRoute,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn validate_clients(
    raw_clients: Vec<RawClientConfig>,
    routes: &BTreeMap<String, VirtualRoute>,
) -> Result<Vec<ClientConfig>, FabricConfigError> {
    if raw_clients.is_empty() {
        return Err(invalid(
            "server.clients",
            "must configure at least one scoped client credential",
        ));
    }
    let mut seen_names = BTreeSet::new();
    let mut clients = Vec::with_capacity(raw_clients.len());
    for raw in raw_clients {
        validate_name("server.clients.name", &raw.name)?;
        if !seen_names.insert(raw.name.clone()) {
            return Err(invalid(
                "server.clients.name",
                format!("duplicate client `{}`", raw.name),
            ));
        }
        validate_env_name("server.clients.api_key_env", &raw.api_key_env)?;
        if let Some(requests_per_minute) = raw.requests_per_minute {
            validate_positive_range(
                "server.clients.requests_per_minute",
                requests_per_minute,
                MAX_REQUESTS_PER_MINUTE,
            )?;
        }
        let requests_per_minute = raw.requests_per_minute;
        let force_local_only = match raw.privacy {
            None => false,
            Some(RoutePrivacy::LocalOnly) => true,
            Some(_) => {
                return Err(invalid(
                    "server.clients.privacy",
                    "only `local_only` may be forced on a client credential",
                ));
            }
        };
        let allowed_routes = match raw.allowed_routes {
            None => None,
            Some(list) => {
                if list.is_empty() {
                    return Err(invalid(
                        "server.clients.allowed_routes",
                        "must be omitted or contain at least one route name",
                    ));
                }
                let mut set = BTreeSet::new();
                for route in list {
                    validate_name("server.clients.allowed_routes", &route)?;
                    if !routes.contains_key(&route) {
                        return Err(invalid(
                            "server.clients.allowed_routes",
                            format!("unknown virtual route `{route}`"),
                        ));
                    }
                    set.insert(route);
                }
                Some(set)
            }
        };
        clients.push(ClientConfig {
            name: raw.name,
            api_key_env: raw.api_key_env,
            role: raw.role,
            allowed_routes,
            force_local_only,
            requests_per_minute,
        });
    }
    Ok(clients)
}

pub(super) fn validate_providers(
    raw_providers: Vec<RawProviderConfig>,
) -> Result<BTreeMap<String, ProviderConfig>, FabricConfigError> {
    let mut providers = BTreeMap::new();
    for raw in raw_providers {
        validate_name("fabric.providers.name", &raw.name)?;
        validate_model("fabric.providers.model", &raw.model)?;

        let max_in_flight = raw.max_in_flight.unwrap_or(DEFAULT_PROVIDER_MAX_IN_FLIGHT);
        let max_active_sessions = raw.max_active_sessions.unwrap_or(max_in_flight);
        let timeout_ms = raw.timeout_ms.unwrap_or(DEFAULT_PROVIDER_TIMEOUT_MS);
        let queue_timeout_ms = raw.queue_timeout_ms.unwrap_or(DEFAULT_QUEUE_TIMEOUT_MS);
        let max_queue_depth = raw.max_queue_depth.unwrap_or(DEFAULT_MAX_QUEUE_DEPTH);
        let readiness_ttl_ms = raw
            .readiness_ttl_ms
            .unwrap_or(DEFAULT_PROVIDER_READINESS_TTL_MS);
        let readiness_timeout_ms = raw
            .readiness_timeout_ms
            .unwrap_or(DEFAULT_PROVIDER_READINESS_TIMEOUT_MS);

        validate_positive_range(
            "fabric.providers.max_in_flight",
            max_in_flight,
            MAX_CONCURRENCY,
        )?;
        validate_positive_range(
            "fabric.providers.max_active_sessions",
            max_active_sessions,
            MAX_CONCURRENCY,
        )?;
        validate_positive_range(
            "fabric.providers.timeout_ms",
            timeout_ms,
            MAX_UPSTREAM_TIMEOUT_MS,
        )?;
        validate_first_byte_timeout(
            "fabric.providers.first_byte_timeout_ms",
            timeout_ms,
            raw.first_byte_timeout_ms,
        )?;
        validate_u64_max(
            "fabric.providers.queue_timeout_ms",
            queue_timeout_ms,
            MAX_QUEUE_TIMEOUT_MS,
        )?;
        validate_usize_max(
            "fabric.providers.max_queue_depth",
            max_queue_depth,
            MAX_QUEUE_DEPTH,
        )?;
        validate_u64_max(
            "fabric.providers.readiness_ttl_ms",
            readiness_ttl_ms,
            MAX_PROVIDER_READINESS_TTL_MS,
        )?;
        validate_positive_range(
            "fabric.providers.readiness_timeout_ms",
            readiness_timeout_ms,
            MAX_PROVIDER_READINESS_TIMEOUT_MS,
        )?;
        if raw.temperature.is_some_and(|t| !t.is_finite()) {
            return Err(invalid(
                "fabric.providers.temperature",
                "must be finite when configured",
            ));
        }
        if raw.max_tokens == Some(0) {
            return Err(invalid(
                "fabric.providers.max_tokens",
                "must be greater than zero when configured",
            ));
        }
        if raw.cost_tier.is_some() && raw.profile != ProviderProfile::OpenRouterAuto {
            return Err(invalid(
                "fabric.providers.cost_tier",
                "cost_tier is accepted only when profile = `open_router_auto`",
            ));
        }

        let quota = validate_provider_quota(
            raw.quota_command,
            raw.quota_poll_interval_s,
            raw.quota_stale_after_s,
            raw.on_stale,
            raw.windows,
        )?;

        let runtime = match raw.kind {
            ProviderKind::Http => {
                if raw.executable.is_some() {
                    return Err(invalid(
                        "fabric.providers.executable",
                        "is accepted only for codex_cli providers",
                    ));
                }
                let endpoint = raw.endpoint.as_deref().ok_or_else(|| {
                    invalid(
                        "fabric.providers.endpoint",
                        "is required for an HTTP provider",
                    )
                })?;
                let protocol = raw.protocol.ok_or_else(|| {
                    invalid(
                        "fabric.providers.protocol",
                        "is required for an HTTP provider",
                    )
                })?;
                let has_env = raw.api_key_env.is_some();
                let has_command = raw.api_key_command.is_some();
                if has_env == has_command {
                    return Err(invalid(
                        "fabric.providers",
                        "HTTP providers require exactly one of api_key_env or api_key_command",
                    ));
                }
                if let Some(name) = raw.api_key_env.as_deref() {
                    validate_env_name("fabric.providers.api_key_env", name)?;
                }
                if let Some(command) = raw.api_key_command.as_deref() {
                    validate_command("fabric.providers.api_key_command", command)?;
                }
                if raw.profile == ProviderProfile::OpenRouterAuto
                    && protocol != ProviderProtocol::OpenAi
                {
                    return Err(invalid(
                        "fabric.providers.profile",
                        "open_router_auto requires the open_ai protocol",
                    ));
                }
                if protocol == ProviderProtocol::Anthropic && raw.max_tokens.is_none() {
                    return Err(invalid(
                        "fabric.providers.max_tokens",
                        "is required for Anthropic-compatible providers",
                    ));
                }
                let credential = match (raw.api_key_env, raw.api_key_command) {
                    (Some(name), None) => ProviderCredentialConfig::Environment(name),
                    (None, Some(command)) => ProviderCredentialConfig::Command(command),
                    _ => unreachable!("exactly one credential source was validated"),
                };
                ProviderRuntimeConfig::Http {
                    endpoint: validate_url("fabric.providers.endpoint", endpoint, true)?,
                    protocol,
                    credential,
                }
            }
            ProviderKind::CodexCli => {
                if raw.endpoint.is_some()
                    || raw.protocol.is_some()
                    || raw.api_key_env.is_some()
                    || raw.api_key_command.is_some()
                    || raw.temperature.is_some()
                    || raw.max_tokens.is_some()
                    || raw.profile != ProviderProfile::Passthrough
                {
                    return Err(invalid(
                        "fabric.providers",
                        "codex_cli does not accept endpoint, protocol, credential, sampling, token, or profile fields",
                    ));
                }
                let executable = raw
                    .executable
                    .unwrap_or_else(|| DEFAULT_CODEX_EXECUTABLE.to_string());
                validate_executable("fabric.providers.executable", &executable)?;
                ProviderRuntimeConfig::CodexCli { executable }
            }
            ProviderKind::ExternalManaged => {
                if raw.endpoint.is_some()
                    || raw.protocol.is_some()
                    || raw.api_key_env.is_some()
                    || raw.api_key_command.is_some()
                    || raw.executable.is_some()
                    || raw.temperature.is_some()
                    || raw.max_tokens.is_some()
                    || raw.profile != ProviderProfile::Passthrough
                {
                    return Err(invalid(
                        "fabric.providers",
                        "external_managed does not accept endpoint, protocol, credential, executable, sampling, token, or profile fields",
                    ));
                }
                ProviderRuntimeConfig::ExternalManaged
            }
        };

        let name = raw.name.clone();
        let provider = ProviderConfig {
            name: raw.name,
            enabled: raw.enabled.unwrap_or(true),
            runtime,
            model: raw.model,
            max_in_flight,
            max_active_sessions,
            timeout_ms,
            first_byte_timeout_ms: raw.first_byte_timeout_ms,
            queue_timeout_ms,
            max_queue_depth,
            readiness_ttl_ms,
            readiness_timeout_ms,
            reasoning_effort: raw.reasoning_effort,
            temperature: raw.temperature,
            max_tokens: raw.max_tokens,
            profile: raw.profile,
            cost_tier: raw.cost_tier,
            quota,
        };
        if providers.insert(name.clone(), provider).is_some() {
            return Err(invalid(
                "fabric.providers.name",
                format!("duplicate provider `{name}`"),
            ));
        }
    }
    Ok(providers)
}

fn validate_provider_quota(
    command: Option<Vec<String>>,
    poll_interval_s: Option<u64>,
    stale_after_s: Option<u64>,
    on_stale: crate::gateway::fabric::QuotaStalePolicy,
    raw_windows: Vec<RawQuotaWindowConfig>,
) -> Result<ProviderQuotaConfig, FabricConfigError> {
    if let Some(argv) = command.as_deref() {
        validate_command("fabric.providers.quota_command", argv)?;
    }
    let poll_interval_s = poll_interval_s.unwrap_or(DEFAULT_QUOTA_POLL_INTERVAL_S);
    if !(MIN_QUOTA_POLL_INTERVAL_S..=MAX_QUOTA_POLL_INTERVAL_S).contains(&poll_interval_s) {
        return Err(invalid(
            "fabric.providers.quota_poll_interval_s",
            format!("must be between {MIN_QUOTA_POLL_INTERVAL_S} and {MAX_QUOTA_POLL_INTERVAL_S}"),
        ));
    }
    let stale_after_s = stale_after_s.unwrap_or(DEFAULT_QUOTA_STALE_AFTER_S);
    if !(MIN_QUOTA_STALE_AFTER_S..=MAX_QUOTA_STALE_AFTER_S).contains(&stale_after_s) {
        return Err(invalid(
            "fabric.providers.quota_stale_after_s",
            format!("must be between {MIN_QUOTA_STALE_AFTER_S} and {MAX_QUOTA_STALE_AFTER_S}"),
        ));
    }
    let mut seen_windows = BTreeSet::new();
    let mut windows = Vec::with_capacity(raw_windows.len());
    for raw in raw_windows {
        validate_name("fabric.providers.windows.name", &raw.name)?;
        if !seen_windows.insert(raw.name.clone()) {
            return Err(invalid(
                "fabric.providers.windows.name",
                format!("duplicate quota window `{}`", raw.name),
            ));
        }
        validate_percentage("fabric.providers.windows.admit_cap_pct", raw.admit_cap_pct)?;
        let hard_cap_pct = raw.hard_cap_pct.unwrap_or(raw.admit_cap_pct);
        validate_percentage("fabric.providers.windows.hard_cap_pct", hard_cap_pct)?;
        if hard_cap_pct < raw.admit_cap_pct {
            return Err(invalid(
                "fabric.providers.windows.hard_cap_pct",
                "must be greater than or equal to admit_cap_pct",
            ));
        }
        let mut squeeze = Vec::with_capacity(raw.squeeze.len());
        for step in raw.squeeze {
            if !step.before_reset_hours.is_finite() || step.before_reset_hours <= 0.0 {
                return Err(invalid(
                    "fabric.providers.windows.squeeze.before_reset_hours",
                    "must be a finite positive number of hours",
                ));
            }
            validate_percentage(
                "fabric.providers.windows.squeeze.admit_cap_pct",
                step.admit_cap_pct,
            )?;
            let step_hard = step.hard_cap_pct.unwrap_or(step.admit_cap_pct);
            validate_percentage("fabric.providers.windows.squeeze.hard_cap_pct", step_hard)?;
            if step_hard < step.admit_cap_pct {
                return Err(invalid(
                    "fabric.providers.windows.squeeze.hard_cap_pct",
                    "must be greater than or equal to admit_cap_pct",
                ));
            }
            squeeze.push(QuotaSqueezeStep {
                before_reset_hours: step.before_reset_hours,
                admit_cap_pct: step.admit_cap_pct,
                hard_cap_pct: step_hard,
            });
        }
        // Sort ascending by hours before reset so the tightest matching window wins cleanly.
        squeeze.sort_by(|a, b| a.before_reset_hours.total_cmp(&b.before_reset_hours));
        windows.push(QuotaWindowConfig {
            name: raw.name,
            admit_cap_pct: raw.admit_cap_pct,
            hard_cap_pct,
            squeeze,
        });
    }
    Ok(ProviderQuotaConfig {
        command,
        poll_interval_s,
        stale_after_s,
        on_stale,
        windows,
    })
}

pub(super) fn validate_routes(
    raw_routes: Vec<RawVirtualRoute>,
    pools: &BTreeMap<String, LocalPoolConfig>,
    providers: &BTreeMap<String, ProviderConfig>,
) -> Result<BTreeMap<String, VirtualRoute>, FabricConfigError> {
    let mut routes = BTreeMap::new();
    for raw in raw_routes {
        validate_name("routing.routes.model", &raw.model)?;
        if raw.model == "auto" {
            return Err(invalid(
                "routing.routes.model",
                "`auto` is reserved for the configured default-model alias",
            ));
        }
        if raw.tiers.is_empty() {
            return Err(invalid(
                "routing.routes.tiers",
                "must include at least one tier",
            ));
        }
        if let Some(queue_timeout_ms) = raw.queue_timeout_ms {
            validate_u64_max(
                "routing.routes.queue_timeout_ms",
                queue_timeout_ms,
                MAX_QUEUE_TIMEOUT_MS,
            )?;
        }

        let mut tiers = Vec::with_capacity(raw.tiers.len());
        let mut saw_provider = false;
        let mut seen = BTreeSet::new();

        for raw_tier in raw.tiers {
            if raw_tier.targets.is_empty() {
                return Err(invalid(
                    "routing.routes.tiers.targets",
                    "each tier must include at least one target",
                ));
            }
            let targets = raw_tier
                .targets
                .iter()
                .map(|target| target.parse::<RouteTarget>())
                .collect::<Result<Vec<_>, _>>()?;

            let mut tier_has_local = false;
            let mut tier_has_provider = false;
            for target in &targets {
                match target {
                    RouteTarget::LocalPool(name) => {
                        if !pools.contains_key(name) {
                            return Err(invalid(
                                "routing.routes.tiers.targets",
                                format!("unknown local pool `{name}`"),
                            ));
                        }
                        if saw_provider {
                            return Err(invalid(
                                "routing.routes.tiers.targets",
                                "local pools must precede providers in a route",
                            ));
                        }
                        if raw.privacy == RoutePrivacy::CloudOnly {
                            return Err(invalid(
                                "routing.routes.privacy",
                                "cloud_only routes cannot reference local pools",
                            ));
                        }
                        tier_has_local = true;
                    }
                    RouteTarget::Provider(name) => {
                        if !providers.contains_key(name) {
                            return Err(invalid(
                                "routing.routes.tiers.targets",
                                format!("unknown provider `{name}`"),
                            ));
                        }
                        if raw.privacy == RoutePrivacy::LocalOnly {
                            return Err(invalid(
                                "routing.routes.privacy",
                                "local_only routes cannot reference providers",
                            ));
                        }
                        saw_provider = true;
                        tier_has_provider = true;
                    }
                }
            }
            // Mixing local pools and cloud providers inside one re-orderable tier
            // would allow a strategy like `least_lanes` to pick cloud before local.
            if tier_has_local && tier_has_provider {
                return Err(invalid(
                    "routing.routes.tiers",
                    "a single tier cannot mix local pools and cloud providers; place local pools in an earlier tier",
                ));
            }
            for target in &targets {
                if !seen.insert(target.clone()) {
                    return Err(invalid(
                        "routing.routes.tiers.targets",
                        format!("duplicate target `{}`", target.key()),
                    ));
                }
            }
            tiers.push(RouteTier {
                strategy: raw_tier.strategy,
                targets,
            });
        }

        let model = raw.model.clone();
        let route = VirtualRoute {
            model: raw.model,
            privacy: raw.privacy,
            tiers,
            pin_policy: raw.pin_policy,
            require_lease: raw.require_lease,
            priority: raw.priority,
            queue_timeout_ms: raw.queue_timeout_ms,
            default_reasoning_effort: raw
                .default_reasoning_effort
                .unwrap_or(ReasoningEffort::Medium),
            fallback_on: raw
                .fallback_on
                .unwrap_or_else(|| DEFAULT_FALLBACK_TRIGGERS.into_iter().collect()),
        };
        if routes.insert(model.clone(), route).is_some() {
            return Err(invalid(
                "routing.routes.model",
                format!("duplicate virtual model `{model}`"),
            ));
        }
    }
    Ok(routes)
}
