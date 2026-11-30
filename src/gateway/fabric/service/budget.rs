//! Budget snapshots, quota pushes, bounded runtime overrides, and usage ledger queries.

use super::control::ControlError;
use super::{FabricGatewayService, FabricUpstreamTransport, LiveRuntime};
use crate::gateway::{
    auth::AuthenticatedClient,
    fabric::{
        FABRIC_CONFIG_VERSION, ProviderKind,
        quota::{
            BudgetDecision, EvaluatedWindow, QuotaPushPayload, evaluate_provider_budget,
            evaluate_provider_decision, parse_quota_payload,
        },
        state::{SetOverrideRequest, UsageFilter, UsageSummary},
        time_util::{format_rfc3339_utc, now_epoch_secs},
    },
};
use serde::{Deserialize, Serialize};

const MAX_OVERRIDE_TTL_SECS: u64 = 7 * 86_400; // 7 days

/// Request body for `PUT /v1/providers/{name}/override`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetOverridePayload {
    #[serde(default)]
    pub drained: bool,
    #[serde(default)]
    pub admit_cap_pct: Option<f64>,
    #[serde(default)]
    pub hard_cap_pct: Option<f64>,
    #[serde(default)]
    pub ttl_s: Option<u64>,
    #[serde(default)]
    pub until_reset: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Unified `GET /v1/budget` response payload.
#[derive(Debug, Serialize)]
pub struct BudgetSnapshot {
    pub config_version: i64,
    pub generated_at: String,
    pub resource_groups: Vec<ResourceGroupBudget>,
    pub pools: Vec<PoolBudget>,
    pub providers: Vec<ProviderBudget>,
}

#[derive(Debug, Serialize)]
pub struct ResourceGroupBudget {
    pub name: String,
    pub in_flight: usize,
    pub max_in_flight: usize,
    pub active_sessions: usize,
    pub max_active_sessions: Option<usize>,
    pub loaded_model: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct PoolBudget {
    pub name: String,
    pub enabled: bool,
    pub model: String,
    pub model_revision: String,
    pub in_flight: usize,
    pub active_sessions: usize,
    pub max_active_sessions: usize,
}

#[derive(Debug, Serialize)]
pub struct ProviderBudget {
    pub name: String,
    pub enabled: bool,
    pub kind: ProviderKind,
    pub model: String,
    pub available_for_new_lease: bool,
    pub available_for_pinned_turn: bool,
    pub in_flight: usize,
    pub max_in_flight: usize,
    pub active_sessions: usize,
    pub max_active_sessions: usize,
    pub min_headroom_pct: f64,
    pub any_stale: bool,
    pub cooldown_until: Option<String>,
    pub override_active: Option<OverrideView>,
    pub windows: Vec<EvaluatedWindow>,
}

#[derive(Debug, Serialize)]
pub struct OverrideView {
    pub drained: bool,
    pub admit_cap_pct: Option<f64>,
    pub hard_cap_pct: Option<f64>,
    pub expires_at: String,
    pub reason: String,
}

impl<T> FabricGatewayService<T>
where
    T: FabricUpstreamTransport,
{
    pub(crate) fn budget_snapshot(&self) -> BudgetSnapshot {
        let runtime = self.runtime();
        let now = now_epoch_secs();
        let lease_counts = self.store.active_lease_summary(now).unwrap_or_default();
        let active_sessions = lease_counts.by_target;
        let active_groups = lease_counts.by_group;

        let resource_groups = runtime
            .resource_groups
            .iter()
            .map(|(name, group)| ResourceGroupBudget {
                name: name.clone(),
                in_flight: group.in_flight(),
                max_in_flight: group.max_in_flight(),
                active_sessions: active_groups.get(name).copied().unwrap_or(0),
                max_active_sessions: group.max_active_sessions(),
                loaded_model: group.loaded_model(),
            })
            .collect();

        let pools = runtime
            .config
            .local_pools
            .values()
            .map(|pool_cfg| {
                let key = format!("pool:{}", pool_cfg.name);
                let in_flight = runtime
                    .pools
                    .get(&pool_cfg.name)
                    .map_or(0, |pool| pool.in_flight());
                PoolBudget {
                    name: pool_cfg.name.clone(),
                    enabled: pool_cfg.enabled,
                    model: pool_cfg.model.clone(),
                    model_revision: pool_cfg.model_revision.clone(),
                    in_flight,
                    active_sessions: active_sessions.get(&key).copied().unwrap_or(0),
                    max_active_sessions: pool_cfg.total_max_active_sessions(),
                }
            })
            .collect();

        let providers = self.store.with_control_cache(|cache| {
            runtime
                .config
                .providers
                .values()
                .map(|provider_cfg| {
                    let key = format!("provider:{}", provider_cfg.name);
                    let obs = cache.quota_windows(&provider_cfg.name);
                    let cd = cache
                        .active_provider_cooldown(&provider_cfg.name, now)
                        .cloned();
                    let ov = cache.active_override(&provider_cfg.name, now).cloned();
                    let eval = evaluate_provider_budget(provider_cfg, obs, cd, ov, now);
                    let active_lanes = active_sessions.get(&key).copied().unwrap_or(0);
                    let has_lane = active_lanes < provider_cfg.max_active_sessions;
                    ProviderBudget {
                        name: provider_cfg.name.clone(),
                        enabled: provider_cfg.enabled,
                        kind: provider_cfg.runtime.kind(),
                        model: provider_cfg.model.clone(),
                        available_for_new_lease: provider_cfg.enabled
                            && has_lane
                            && eval.new_admission == BudgetDecision::Allowed,
                        available_for_pinned_turn: provider_cfg.enabled
                            && eval.pinned_turn == BudgetDecision::Allowed,
                        in_flight: runtime.providers.in_flight(&provider_cfg.name),
                        max_in_flight: provider_cfg.max_in_flight,
                        active_sessions: active_lanes,
                        max_active_sessions: provider_cfg.max_active_sessions,
                        min_headroom_pct: eval.min_headroom_pct,
                        any_stale: eval.any_stale,
                        cooldown_until: eval.cooldown.map(|c| format_rfc3339_utc(c.until_ts)),
                        override_active: eval.active_override.map(|o| OverrideView {
                            drained: o.drained,
                            admit_cap_pct: o.admit_cap_pct,
                            hard_cap_pct: o.hard_cap_pct,
                            expires_at: format_rfc3339_utc(o.expires_at),
                            reason: o.reason,
                        }),
                        windows: eval.windows,
                    }
                })
                .collect()
        });

        BudgetSnapshot {
            config_version: FABRIC_CONFIG_VERSION,
            generated_at: format_rfc3339_utc(now),
            resource_groups,
            pools,
            providers,
        }
    }

    pub(crate) fn push_provider_quota(
        &self,
        provider: &str,
        payload: QuotaPushPayload,
    ) -> Result<usize, ControlError> {
        let runtime = self.runtime();
        if !runtime.config.providers.contains_key(provider) {
            return Err(ControlError::not_found(
                "unknown_provider",
                format!("unknown provider `{provider}`"),
            ));
        }
        let now = now_epoch_secs();
        let records = parse_quota_payload(provider, &payload, "push", now)
            .map_err(|msg| ControlError::bad_request("invalid_quota_payload", msg))?;
        let count = records.len();
        self.store
            .upsert_quota_windows(&records)
            .map_err(|_| ControlError {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                error_type: "upstream_error",
                code: "state_store_error",
                message: "could not store quota snapshot".to_string(),
                reset_at: None,
            })?;
        Ok(count)
    }

    pub(crate) fn set_provider_override(
        &self,
        provider: &str,
        payload: SetOverridePayload,
    ) -> Result<OverrideView, ControlError> {
        let runtime = self.runtime();
        if !runtime.config.providers.contains_key(provider) {
            return Err(ControlError::not_found(
                "unknown_provider",
                format!("unknown provider `{provider}`"),
            ));
        }
        if let Some(pct) = payload.admit_cap_pct
            && (!pct.is_finite() || !(0.0..=100.0).contains(&pct))
        {
            return Err(ControlError::bad_request(
                "invalid_override",
                "admit_cap_pct must be between 0 and 100",
            ));
        }
        if let Some(pct) = payload.hard_cap_pct
            && (!pct.is_finite() || !(0.0..=100.0).contains(&pct))
        {
            return Err(ControlError::bad_request(
                "invalid_override",
                "hard_cap_pct must be between 0 and 100",
            ));
        }
        if let (Some(admit), Some(hard)) = (payload.admit_cap_pct, payload.hard_cap_pct)
            && hard < admit
        {
            return Err(ControlError::bad_request(
                "invalid_override",
                "hard_cap_pct must be greater than or equal to admit_cap_pct",
            ));
        }

        let now = now_epoch_secs();
        let expires_at = if let Some(ttl_s) = payload.ttl_s {
            if ttl_s == 0 || ttl_s > MAX_OVERRIDE_TTL_SECS {
                return Err(ControlError::bad_request(
                    "invalid_ttl",
                    format!("ttl_s must be between 1 and {MAX_OVERRIDE_TTL_SECS}"),
                ));
            }
            now.saturating_add(i64::try_from(ttl_s).unwrap_or(3_600))
        } else if payload.until_reset {
            self.store
                .provider_quota_windows(provider)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|w| w.resets_at)
                .filter(|ts| *ts > now)
                .min()
                .ok_or_else(|| {
                    ControlError::bad_request(
                        "missing_reset_time",
                        "until_reset requires a known future resets_at timestamp for this provider",
                    )
                })?
        } else {
            return Err(ControlError::bad_request(
                "missing_expiry",
                "override must specify either `ttl_s` or `until_reset = true`",
            ));
        };

        let reason = payload
            .reason
            .unwrap_or_else(|| "operator_override".to_string());
        if reason.len() > 256 || reason.chars().any(char::is_control) {
            return Err(ControlError::bad_request(
                "invalid_reason",
                "reason must be at most 256 printable characters",
            ));
        }
        let saved = self
            .store
            .set_override(&SetOverrideRequest {
                provider: provider.to_string(),
                drained: payload.drained,
                admit_cap_pct: payload.admit_cap_pct,
                hard_cap_pct: payload.hard_cap_pct,
                expires_at,
                reason,
                now_secs: now,
            })
            .map_err(|_| ControlError {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                error_type: "upstream_error",
                code: "state_store_error",
                message: "could not save runtime override".to_string(),
                reset_at: None,
            })?;
        Ok(OverrideView {
            drained: saved.drained,
            admit_cap_pct: saved.admit_cap_pct,
            hard_cap_pct: saved.hard_cap_pct,
            expires_at: format_rfc3339_utc(saved.expires_at),
            reason: saved.reason,
        })
    }

    pub(crate) fn clear_provider_override(&self, provider: &str) -> Result<bool, ControlError> {
        let runtime = self.runtime();
        if !runtime.config.providers.contains_key(provider) {
            return Err(ControlError::not_found(
                "unknown_provider",
                format!("unknown provider `{provider}`"),
            ));
        }
        self.store
            .clear_override(provider)
            .map_err(|_| ControlError {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                error_type: "upstream_error",
                code: "state_store_error",
                message: "could not clear runtime override".to_string(),
                reset_at: None,
            })
    }

    pub(crate) fn query_usage(&self, filter: UsageFilter) -> Result<UsageSummary, ControlError> {
        self.store.query_usage(&filter).map_err(|_| ControlError {
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            error_type: "upstream_error",
            code: "state_store_error",
            message: "could not query usage ledger".to_string(),
            reset_at: None,
        })
    }

    /// Filter visible `/v1/models` IDs for one authenticated client.
    pub(crate) fn client_model_ids(&self, client: &AuthenticatedClient) -> Vec<String> {
        let runtime = self.runtime();
        runtime
            .model_ids
            .iter()
            .filter(|id| {
                let resolved = runtime.config.resolve_route_name(id);
                client.allows_route(resolved)
            })
            .cloned()
            .collect()
    }

    /// Snapshot live configured provider budget staleness (used by readiness `degraded`).
    pub(super) fn any_quota_stale(&self, runtime: &LiveRuntime) -> bool {
        let now = now_epoch_secs();
        self.store.with_control_cache(|cache| {
            runtime.config.providers.values().any(|cfg| {
                if !cfg.enabled || cfg.quota.windows.is_empty() {
                    return false;
                }
                evaluate_provider_decision(cfg, cache.quota_windows(&cfg.name), None, None, now)
                    .any_stale
            })
        })
    }
}
