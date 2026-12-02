//! Protocol- and mode-aware lane lease acquisition (`POST /v1/leases`).

use super::{ControlError, LeaseProtocol, LeaseView};
use crate::gateway::{
    auth::AuthenticatedClient,
    fabric::{
        LocalCapability, ProviderProtocol, ProviderRuntimeConfig, RoutePrivacy, RouteTarget,
        policy::{is_bounded_identifier, parse_exclude_target},
        quota::{BudgetDecision, evaluate_provider_decision},
        service::{FabricGatewayService, FabricUpstreamTransport},
        state::{LeaseAcquireError, LeaseMode, NewLeaseRequest},
        time_util::now_epoch_secs,
    },
};
use serde::Deserialize;
use std::collections::BTreeSet;
use uuid::Uuid;

/// Request body for `POST /v1/leases`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcquireLeasePayload {
    pub route: String,
    #[serde(default)]
    pub privacy: Option<RoutePrivacy>,
    #[serde(default)]
    pub protocol: Option<LeaseProtocol>,
    #[serde(default)]
    pub mode: Option<LeaseMode>,
    #[serde(default)]
    pub exclude_targets: Vec<String>,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub ttl_s: Option<u64>,
    #[serde(default)]
    pub lease_id: Option<String>,
}

impl<T> FabricGatewayService<T>
where
    T: FabricUpstreamTransport,
{
    /// Acquire a pinned lane lease across proxied pools/providers and `external_managed` CLIs.
    pub(crate) async fn acquire_lease(
        &self,
        client: &AuthenticatedClient,
        payload: AcquireLeasePayload,
    ) -> Result<LeaseView, ControlError> {
        let runtime = self.runtime();
        let now = now_epoch_secs();

        if payload.mode == Some(LeaseMode::Native) && payload.protocol.is_some() {
            return Err(ControlError::bad_request(
                "invalid_lease_mode",
                "native leases cannot specify a proxy wire protocol",
            ));
        }

        let resolved_route = runtime.config.resolve_route_name(&payload.route);
        if !client.allows_route(resolved_route) {
            return Err(ControlError {
                status: axum::http::StatusCode::FORBIDDEN,
                error_type: "permission_error",
                code: "route_not_allowed",
                message: "client credential is not permitted to use this virtual route".to_string(),
                reset_at: None,
            });
        }

        let local_only =
            client.force_local_only || payload.privacy == Some(RoutePrivacy::LocalOnly);
        let mut exclusions = BTreeSet::new();
        for raw in &payload.exclude_targets {
            let parsed = parse_exclude_target(raw, true).ok_or_else(|| {
                ControlError::bad_request(
                    "invalid_exclude_target",
                    "exclude_targets entries must be `pool:<name>`, `provider:<name>`, or a provider name",
                )
            })?;
            exclusions.insert(parsed);
        }

        if let Some(job_id) = payload.job_id.as_deref()
            && !is_bounded_identifier(job_id)
        {
            return Err(ControlError::bad_request(
                "invalid_job_id",
                "job_id must use 1..=128 ASCII letters, digits, dots, underscores, or hyphens",
            ));
        }

        let lease_id = match payload.lease_id {
            Some(custom) => {
                if !is_bounded_identifier(&custom) {
                    return Err(ControlError::bad_request(
                        "invalid_lease_id",
                        "lease_id must use 1..=128 ASCII identifier characters",
                    ));
                }
                custom
            }
            None => format!("ls-{}", Uuid::new_v4()),
        };

        let ttl_secs = match payload.ttl_s {
            Some(ttl) if (10..=86_400).contains(&ttl) => i64::try_from(ttl).unwrap_or(1_800),
            Some(_) => {
                return Err(ControlError::bad_request(
                    "invalid_ttl",
                    "ttl_s must be between 10 and 86400 seconds",
                ));
            }
            None => i64::try_from(runtime.config.server.default_lease_ttl_s).unwrap_or(1_800),
        };

        let plan = runtime
            .config
            .route_plan_with_exclusions(&payload.route, local_only, &exclusions)
            .map_err(|error| ControlError::bad_request("routing_error", error.to_string()))?;

        let candidates = self.order_plan_targets(&runtime, &plan, now);
        let mut earliest_reset: Option<i64> = None;
        let mut saw_budget_or_cooldown = false;

        for candidate in candidates {
            match candidate {
                RouteTarget::LocalPool(pool_name) => {
                    if payload.mode == Some(LeaseMode::Native) {
                        continue;
                    }
                    let Some(pool) = runtime.pools.get(&pool_name) else {
                        continue;
                    };
                    let caps = &pool.config().capabilities;
                    let lease_proto = match payload.protocol {
                        None => {
                            if !caps.contains(&LocalCapability::Chat)
                                && !caps.contains(&LocalCapability::Messages)
                            {
                                continue;
                            }
                            None
                        }
                        Some(LeaseProtocol::ChatCompletions) => {
                            if !caps.contains(&LocalCapability::Chat) {
                                continue;
                            }
                            Some(LeaseProtocol::ChatCompletions.as_str().to_string())
                        }
                        Some(LeaseProtocol::AnthropicMessages) => {
                            if !caps.contains(&LocalCapability::Messages) {
                                continue;
                            }
                            Some(LeaseProtocol::AnthropicMessages.as_str().to_string())
                        }
                        Some(LeaseProtocol::OpenAiResponses) => continue,
                    };
                    let member_counts = self
                        .store
                        .active_pool_member_counts(&pool_name, now)
                        .unwrap_or_default();
                    let Some((member_name, group_name, member_max_sessions)) =
                        pool.select_member_for_lease(&member_counts).await
                    else {
                        continue;
                    };
                    let target_max = pool.config().total_max_active_sessions();
                    let group_max = group_name.as_deref().and_then(|g| {
                        runtime
                            .config
                            .resource_groups
                            .get(g)
                            .and_then(|rg| rg.max_active_sessions)
                    });
                    let req = NewLeaseRequest {
                        lease_id: lease_id.clone(),
                        client_name: client.name.clone(),
                        route: plan.model.clone(),
                        mode: LeaseMode::Proxy,
                        target_kind: "pool".to_string(),
                        target_name: pool_name.clone(),
                        member_name: Some(member_name),
                        resource_group: group_name,
                        model: pool.config().model.clone(),
                        model_revision: Some(pool.config().model_revision.clone()),
                        protocol: lease_proto,
                        privacy: plan.privacy.as_str().to_string(),
                        job_id: payload.job_id.clone(),
                        now_secs: now,
                        ttl_secs,
                        target_max_sessions: target_max,
                        member_max_sessions: Some(member_max_sessions),
                        group_max_sessions: group_max,
                    };
                    match self.store.try_acquire_lease(&req) {
                        Ok(record) => return Ok(LeaseView::from_record(record, None)),
                        Err(LeaseAcquireError::DuplicateLease) => return Err(duplicate_lease()),
                        Err(
                            LeaseAcquireError::TargetBusy
                            | LeaseAcquireError::MemberBusy
                            | LeaseAcquireError::ResourceGroupBusy,
                        ) => continue,
                        Err(_) => {
                            return Err(ControlError::store_error("could not persist lane lease"));
                        }
                    }
                }
                RouteTarget::Provider(provider_name) => {
                    let Some(provider_cfg) = runtime.config.providers.get(&provider_name) else {
                        continue;
                    };
                    if !provider_cfg.enabled {
                        continue;
                    }
                    let Some((mode, protocol)) = provider_lease_mode_and_protocol(
                        &provider_cfg.runtime,
                        payload.mode,
                        payload.protocol,
                    ) else {
                        continue;
                    };

                    let budget = self.store.with_control_cache(|cache| {
                        evaluate_provider_decision(
                            provider_cfg,
                            cache.quota_windows(&provider_name),
                            cache.active_provider_cooldown(&provider_name, now),
                            cache.active_override(&provider_name, now),
                            now,
                        )
                    });
                    match budget.new_admission {
                        BudgetDecision::Allowed => {}
                        BudgetDecision::Cooldown { until_ts } => {
                            saw_budget_or_cooldown = true;
                            earliest_reset = Some(match earliest_reset {
                                Some(cur) => cur.min(until_ts),
                                None => until_ts,
                            });
                            continue;
                        }
                        BudgetDecision::BudgetExhausted { reset_at } => {
                            saw_budget_or_cooldown = true;
                            if let Some(ts) = reset_at {
                                earliest_reset = Some(match earliest_reset {
                                    Some(cur) => cur.min(ts),
                                    None => ts,
                                });
                            }
                            continue;
                        }
                    }

                    let req = NewLeaseRequest {
                        lease_id: lease_id.clone(),
                        client_name: client.name.clone(),
                        route: plan.model.clone(),
                        mode,
                        target_kind: "provider".to_string(),
                        target_name: provider_name.clone(),
                        member_name: None,
                        resource_group: None,
                        model: provider_cfg.model.clone(),
                        model_revision: None,
                        protocol,
                        privacy: plan.privacy.as_str().to_string(),
                        job_id: payload.job_id.clone(),
                        now_secs: now,
                        ttl_secs,
                        target_max_sessions: provider_cfg.max_active_sessions,
                        member_max_sessions: None,
                        group_max_sessions: None,
                    };
                    match self.store.try_acquire_lease(&req) {
                        Ok(record) => return Ok(LeaseView::from_record(record, None)),
                        Err(LeaseAcquireError::DuplicateLease) => return Err(duplicate_lease()),
                        Err(
                            LeaseAcquireError::TargetBusy
                            | LeaseAcquireError::MemberBusy
                            | LeaseAcquireError::ResourceGroupBusy,
                        ) => continue,
                        Err(_) => {
                            return Err(ControlError::store_error("could not persist lane lease"));
                        }
                    }
                }
            }
        }

        if saw_budget_or_cooldown {
            Err(ControlError {
                status: axum::http::StatusCode::TOO_MANY_REQUESTS,
                error_type: "rate_limit_error",
                code: "no_budget_eligible_target",
                message: "all eligible route targets are capped, drained, or cooling down"
                    .to_string(),
                reset_at: earliest_reset,
            })
        } else {
            Err(ControlError {
                status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
                error_type: "upstream_error",
                code: "no_eligible_lease_target",
                message: "no eligible route target has open lane capacity right now".to_string(),
                reset_at: None,
            })
        }
    }
}

fn provider_lease_mode_and_protocol(
    runtime: &ProviderRuntimeConfig,
    requested_mode: Option<LeaseMode>,
    requested_protocol: Option<LeaseProtocol>,
) -> Option<(LeaseMode, Option<String>)> {
    match runtime {
        ProviderRuntimeConfig::ExternalManaged => {
            if requested_mode == Some(LeaseMode::Proxy) || requested_protocol.is_some() {
                return None;
            }
            Some((LeaseMode::Native, None))
        }
        ProviderRuntimeConfig::CodexCli { .. } => {
            if requested_mode == Some(LeaseMode::Native)
                || matches!(
                    requested_protocol,
                    Some(LeaseProtocol::AnthropicMessages | LeaseProtocol::OpenAiResponses)
                )
            {
                return None;
            }
            let protocol = requested_protocol.map_or("codex_cli", LeaseProtocol::as_str);
            Some((LeaseMode::Proxy, Some(protocol.to_string())))
        }
        ProviderRuntimeConfig::Http {
            protocol: prov_proto,
            ..
        } => {
            if requested_mode == Some(LeaseMode::Native) {
                return None;
            }
            if let Some(req_proto) = requested_protocol {
                let compatible = match req_proto {
                    LeaseProtocol::ChatCompletions => matches!(
                        prov_proto,
                        ProviderProtocol::OpenAi | ProviderProtocol::Anthropic
                    ),
                    LeaseProtocol::AnthropicMessages => *prov_proto == ProviderProtocol::Anthropic,
                    LeaseProtocol::OpenAiResponses => {
                        *prov_proto == ProviderProtocol::OpenAiResponses
                    }
                };
                if !compatible {
                    return None;
                }
                return Some((LeaseMode::Proxy, Some(req_proto.as_str().to_string())));
            }
            Some((LeaseMode::Proxy, Some(prov_proto.as_str().to_string())))
        }
    }
}

fn duplicate_lease() -> ControlError {
    ControlError {
        status: axum::http::StatusCode::CONFLICT,
        error_type: "invalid_request_error",
        code: "duplicate_lease_id",
        message: "lease_id is already active".to_string(),
        reset_at: None,
    }
}

#[cfg(test)]
#[path = "acquire_tests.rs"]
mod tests;
