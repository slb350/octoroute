//! Control-plane lane lease lifecycle (`POST/GET/DELETE /v1/leases*`) and shared control errors.

pub use super::budget::SetOverridePayload;

use super::{FabricGatewayService, FabricUpstreamTransport};
use crate::gateway::{
    auth::AuthenticatedClient,
    fabric::{
        ProviderRuntimeConfig, RoutePrivacy, RouteTarget,
        policy::is_bounded_identifier,
        quota::{BudgetDecision, evaluate_provider_decision},
        state::{
            LeaseAcquireError, LeaseMode, LeaseRecord, LeaseReleaseReport, NewLeaseRequest,
            UsageAggregate,
        },
        time_util::{format_rfc3339_utc, now_epoch_secs},
    },
};
use serde::{Deserialize, Serialize};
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
    pub exclude_targets: Vec<String>,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub ttl_s: Option<u64>,
    #[serde(default)]
    pub lease_id: Option<String>,
}

/// Optional request body for `POST /v1/leases/{id}/heartbeat`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatLeasePayload {
    #[serde(default)]
    pub ttl_s: Option<u64>,
}

/// Optional request body for `DELETE /v1/leases/{id}` (especially for `external_managed` lanes).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseLeasePayload {
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub usage: Option<ReportedLeaseUsage>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportedLeaseUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

/// Public JSON view of a lane lease.
#[derive(Debug, Serialize)]
pub struct LeaseView {
    pub lease_id: String,
    pub client: String,
    pub route: String,
    pub mode: LeaseMode,
    pub target: String,
    pub member: Option<String>,
    pub resource_group: Option<String>,
    pub model: String,
    pub model_revision: Option<String>,
    pub protocol: Option<String>,
    pub privacy: String,
    pub job_id: Option<String>,
    pub created_at: String,
    pub last_activity_at: String,
    pub expires_at: String,
    pub released_at: Option<String>,
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageAggregate>,
}

impl LeaseView {
    pub(crate) fn from_record(record: LeaseRecord, usage: Option<UsageAggregate>) -> Self {
        let target = record.target_key();
        Self {
            lease_id: record.lease_id,
            client: record.client_name,
            route: record.route,
            mode: record.mode,
            target,
            member: record.member_name,
            resource_group: record.resource_group,
            model: record.model,
            model_revision: record.model_revision,
            protocol: record.protocol,
            privacy: record.privacy,
            job_id: record.job_id,
            created_at: format_rfc3339_utc(record.created_at),
            last_activity_at: format_rfc3339_utc(record.last_activity_at),
            expires_at: format_rfc3339_utc(record.expires_at),
            released_at: record.released_at.map(format_rfc3339_utc),
            outcome: record.outcome,
            usage,
        }
    }
}

/// Control-plane failure mapped cleanly to HTTP statuses.
#[derive(Debug)]
pub(crate) struct ControlError {
    pub(crate) status: axum::http::StatusCode,
    pub(crate) error_type: &'static str,
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) reset_at: Option<i64>,
}

impl ControlError {
    pub(super) fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::BAD_REQUEST,
            error_type: "invalid_request_error",
            code,
            message: message.into(),
            reset_at: None,
        }
    }

    pub(super) fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::NOT_FOUND,
            error_type: "invalid_request_error",
            code,
            message: message.into(),
            reset_at: None,
        }
    }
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
            let parsed = raw
                .parse::<RouteTarget>()
                .or_else(|_| {
                    if is_bounded_identifier(raw) {
                        Ok(RouteTarget::Provider(raw.clone()))
                    } else {
                        Err(())
                    }
                })
                .map_err(|_| {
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
                    let Some(pool) = runtime.pools.get(&pool_name) else {
                        continue;
                    };
                    let Some((member_name, group_name, _member_sessions)) =
                        pool.select_member_for_lease().await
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
                        protocol: Some("chat_completions".to_string()),
                        privacy: plan.privacy.as_str().to_string(),
                        job_id: payload.job_id.clone(),
                        now_secs: now,
                        ttl_secs,
                        target_max_sessions: target_max,
                        group_max_sessions: group_max,
                    };
                    match self.store.try_acquire_lease(&req) {
                        Ok(record) => return Ok(LeaseView::from_record(record, None)),
                        Err(LeaseAcquireError::DuplicateLease) => {
                            return Err(ControlError {
                                status: axum::http::StatusCode::CONFLICT,
                                error_type: "invalid_request_error",
                                code: "duplicate_lease_id",
                                message: "lease_id is already active".to_string(),
                                reset_at: None,
                            });
                        }
                        Err(
                            LeaseAcquireError::TargetBusy | LeaseAcquireError::ResourceGroupBusy,
                        ) => {
                            continue;
                        }
                        Err(_) => {
                            return Err(ControlError {
                                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                error_type: "upstream_error",
                                code: "state_store_error",
                                message: "could not persist lane lease".to_string(),
                                reset_at: None,
                            });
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

                    let (mode, protocol) = match &provider_cfg.runtime {
                        ProviderRuntimeConfig::Http { protocol, .. } => {
                            (LeaseMode::Proxy, Some(protocol.as_str().to_string()))
                        }
                        ProviderRuntimeConfig::CodexCli { .. } => {
                            (LeaseMode::Proxy, Some("codex_cli".to_string()))
                        }
                        ProviderRuntimeConfig::ExternalManaged => (LeaseMode::Native, None),
                    };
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
                        group_max_sessions: None,
                    };
                    match self.store.try_acquire_lease(&req) {
                        Ok(record) => return Ok(LeaseView::from_record(record, None)),
                        Err(LeaseAcquireError::DuplicateLease) => {
                            return Err(ControlError {
                                status: axum::http::StatusCode::CONFLICT,
                                error_type: "invalid_request_error",
                                code: "duplicate_lease_id",
                                message: "lease_id is already active".to_string(),
                                reset_at: None,
                            });
                        }
                        Err(
                            LeaseAcquireError::TargetBusy | LeaseAcquireError::ResourceGroupBusy,
                        ) => {
                            continue;
                        }
                        Err(_) => {
                            return Err(ControlError {
                                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                error_type: "upstream_error",
                                code: "state_store_error",
                                message: "could not persist lane lease".to_string(),
                                reset_at: None,
                            });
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

    pub(crate) fn list_leases(&self) -> Result<Vec<LeaseView>, ControlError> {
        let now = now_epoch_secs();
        let records = self
            .store
            .list_active_leases(now)
            .map_err(|_| ControlError {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                error_type: "upstream_error",
                code: "state_store_error",
                message: "could not read active leases".to_string(),
                reset_at: None,
            })?;
        Ok(records
            .into_iter()
            .map(|r| LeaseView::from_record(r, None))
            .collect())
    }

    pub(crate) fn get_lease(&self, lease_id: &str) -> Result<LeaseView, ControlError> {
        let record = self
            .store
            .get_lease(lease_id)
            .map_err(|_| ControlError {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                error_type: "upstream_error",
                code: "state_store_error",
                message: "could not look up lease".to_string(),
                reset_at: None,
            })?
            .ok_or_else(|| ControlError::not_found("lease_not_found", "unknown lease_id"))?;
        let usage = self.store.lease_usage(&record.lease_id).ok();
        Ok(LeaseView::from_record(record, usage))
    }

    pub(crate) fn heartbeat_lease(
        &self,
        lease_id: &str,
        payload: HeartbeatLeasePayload,
    ) -> Result<LeaseView, ControlError> {
        let runtime = self.runtime();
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
        let record = self
            .store
            .heartbeat_lease(lease_id, now_epoch_secs(), ttl_secs)
            .map_err(|_| ControlError {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                error_type: "upstream_error",
                code: "state_store_error",
                message: "could not heartbeat lease".to_string(),
                reset_at: None,
            })?
            .ok_or_else(|| {
                ControlError::not_found("lease_not_active", "lease not found or already expired")
            })?;
        Ok(LeaseView::from_record(record, None))
    }

    pub(crate) fn release_lease(
        &self,
        lease_id: &str,
        payload: ReleaseLeasePayload,
    ) -> Result<LeaseView, ControlError> {
        if let Some(outcome) = payload.outcome.as_deref()
            && (outcome.trim().is_empty()
                || outcome.len() > 128
                || outcome.chars().any(char::is_control))
        {
            return Err(ControlError::bad_request(
                "invalid_outcome",
                "outcome must be 1..=128 printable characters",
            ));
        }
        let runtime = self.runtime();
        let report = LeaseReleaseReport {
            outcome: payload.outcome,
            input_tokens: payload.usage.as_ref().map_or(0, |u| u.input_tokens),
            output_tokens: payload.usage.as_ref().map_or(0, |u| u.output_tokens),
            cache_read_tokens: payload.usage.as_ref().map_or(0, |u| u.cache_read_tokens),
            cache_write_tokens: payload.usage.as_ref().map_or(0, |u| u.cache_write_tokens),
        };
        let (record, newly_released) = self
            .store
            .release_lease(lease_id, now_epoch_secs(), Some(&report))
            .map_err(|_| ControlError {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                error_type: "upstream_error",
                code: "state_store_error",
                message: "could not release lease".to_string(),
                reset_at: None,
            })?
            .ok_or_else(|| ControlError::not_found("lease_not_found", "unknown lease_id"))?;
        if newly_released {
            runtime.metrics.record_tokens(
                &record.target_key(),
                report.input_tokens,
                report.output_tokens,
                report.cache_read_tokens,
                report.cache_write_tokens,
            );
        }
        let usage = self.store.lease_usage(&record.lease_id).ok();
        Ok(LeaseView::from_record(record, usage))
    }
}
