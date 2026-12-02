//! Tiered route execution, strict session pinning, target ordering, and governing rejections.

use super::responses::{
    fallback_trigger, pool_state_error, provider_fallback_trigger, provider_state_error,
};
use super::{FabricGatewayService, FabricUpstreamTransport, LiveRuntime};
use crate::gateway::{
    auth::AuthenticatedClient,
    fabric::{
        PinPolicy, PoolAdmissionState, ProviderAdmissionState, RoutePlan, RouteTarget,
        TierStrategy,
        http_support::error_response,
        metrics::{fallback_trigger_label, pool_state_label},
        policy::RequestDirectives,
        quota::evaluate_provider_decision,
        state::{LeaseMode, LeaseRecord, RebindLeaseTarget},
        time_util::now_epoch_secs,
    },
    request::GatewayRequest,
};
use axum::{
    body::Body,
    http::{Response, StatusCode},
};
use std::{collections::BTreeMap, time::Instant};

#[derive(Debug, Clone, Copy)]
pub(super) enum StepRejection {
    Pool(PoolAdmissionState),
    Provider {
        state: ProviderAdmissionState,
        reset_at: Option<i64>,
    },
}

const OPERATOR_CREDENTIAL: u8 = 0;
const CLIENT_TERMINAL: u8 = 1;
const CAPACITY: u8 = 2;
const INCONSISTENT: u8 = 3;

impl StepRejection {
    fn into_response(self, request_id: &str, now_secs: i64) -> Response<Body> {
        match self {
            Self::Pool(state) => pool_state_error(state, request_id),
            Self::Provider { state, reset_at } => {
                provider_state_error(state, request_id, reset_at, now_secs)
            }
        }
    }

    fn governing(current: Option<Self>, next: Self) -> Self {
        match current {
            Some(current) if current.rank() <= next.rank() => current,
            _ => next,
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Pool(state) => match state {
                PoolAdmissionState::Unauthenticated => OPERATOR_CREDENTIAL,
                PoolAdmissionState::Incompatible | PoolAdmissionState::ContextOverflow => {
                    CLIENT_TERMINAL
                }
                PoolAdmissionState::Disabled
                | PoolAdmissionState::Unhealthy
                | PoolAdmissionState::TokenCountUnavailable
                | PoolAdmissionState::Busy => CAPACITY,
                PoolAdmissionState::Ready => INCONSISTENT,
            },
            Self::Provider { state, .. } => match state {
                ProviderAdmissionState::Unauthenticated => OPERATOR_CREDENTIAL,
                ProviderAdmissionState::Incompatible => CLIENT_TERMINAL,
                ProviderAdmissionState::Disabled
                | ProviderAdmissionState::Unavailable
                | ProviderAdmissionState::Busy
                | ProviderAdmissionState::BudgetExhausted
                | ProviderAdmissionState::RateLimited => CAPACITY,
                ProviderAdmissionState::Ready => INCONSISTENT,
            },
        }
    }
}

pub(super) enum StepOutcome {
    Committed(Box<Response<Body>>),
    FallForward(Option<StepRejection>),
    Rejected(StepRejection),
}

/// Request execution context passed into route dispatch.
#[derive(Clone, Copy)]
pub(super) struct DispatchContext<'a> {
    pub(super) client: &'a AuthenticatedClient,
    pub(super) directives: &'a RequestDirectives,
    pub(super) request_id: &'a str,
    pub(super) started_at: Instant,
    pub(super) skip_implicit_lease: bool,
}

impl<T> FabricGatewayService<T>
where
    T: FabricUpstreamTransport,
{
    pub(super) async fn dispatch_route(
        &self,
        runtime: &LiveRuntime,
        request: &GatewayRequest,
        plan: &RoutePlan,
        ctx: &DispatchContext<'_>,
    ) -> Response<Body> {
        let now = now_epoch_secs();
        if let Some(session_id) = ctx.directives.session_id.as_deref()
            && let Ok(Some(lease)) = self.store.get_lease(session_id)
            && lease.is_active(now)
        {
            return self
                .dispatch_pinned_lease(runtime, request, plan, &lease, ctx, now)
                .await;
        }
        if plan.require_lease {
            return error_response(
                StatusCode::CONFLICT,
                "this route requires an active lease acquired via POST /v1/leases",
                "invalid_request_error",
                "lease_required",
                ctx.request_id,
            );
        }

        let ordered_steps = self.order_plan_targets(runtime, plan, now);
        self.walk_steps(runtime, request, plan, &ordered_steps, ctx, None, now)
            .await
    }

    pub(super) async fn dispatch_pinned_lease(
        &self,
        runtime: &LiveRuntime,
        request: &GatewayRequest,
        plan: &RoutePlan,
        lease: &LeaseRecord,
        ctx: &DispatchContext<'_>,
        now: i64,
    ) -> Response<Body> {
        if lease.mode == LeaseMode::Native {
            return error_response(
                StatusCode::BAD_REQUEST,
                "this lease is bound to an external_managed native CLI target and cannot be proxied",
                "invalid_request_error",
                "native_lease_cannot_proxy",
                ctx.request_id,
            );
        }
        if lease.route != plan.model {
            return error_response(
                StatusCode::CONFLICT,
                "session lease is bound to a different virtual route",
                "invalid_request_error",
                "session_route_mismatch",
                ctx.request_id,
            );
        }
        if let Some(bound_proto) = lease.protocol.as_deref()
            && matches!(
                bound_proto,
                "chat_completions" | "anthropic_messages" | "open_ai_responses"
            )
            && bound_proto != request.protocol().as_str()
        {
            return error_response(
                StatusCode::CONFLICT,
                "session lease is bound to a different wire protocol",
                "invalid_request_error",
                "session_protocol_mismatch",
                ctx.request_id,
            );
        }

        let ttl_secs = i64::try_from(runtime.config.server.default_lease_ttl_s).unwrap_or(1_800);
        let next_expires_at = now.saturating_add(ttl_secs.max(1));
        if lease.last_activity_at != now || lease.expires_at != next_expires_at {
            let _ = self.store.touch_lease(&lease.lease_id, now, ttl_secs);
        }

        match lease.target_kind.as_str() {
            "pool" => {
                let allow_replica = plan.pin_policy == PinPolicy::SameModelReplica;
                let allow_escalation = plan.pin_policy == PinPolicy::AllowContextEscalation;
                let outcome = self
                    .local_step(
                        runtime,
                        request,
                        plan,
                        &lease.target_name,
                        false,
                        ctx,
                        Some(lease),
                        lease.member_name.as_deref(),
                        allow_replica,
                    )
                    .await;
                match outcome {
                    StepOutcome::Committed(response) => {
                        if allow_replica {
                            let committed_member = response
                                .headers()
                                .get(super::MEMBER_HEADER)
                                .and_then(|v| v.to_str().ok());
                            if committed_member != lease.member_name.as_deref() {
                                let _ = self.rebind_from_response_headers(
                                    runtime,
                                    &lease.lease_id,
                                    &response,
                                    now,
                                );
                            }
                        }
                        *response
                    }
                    StepOutcome::Rejected(StepRejection::Pool(
                        PoolAdmissionState::ContextOverflow,
                    )) if allow_escalation => {
                        let remaining: Vec<RouteTarget> = self
                            .order_plan_targets(runtime, plan, now)
                            .into_iter()
                            .skip_while(|t| {
                                !matches!(t, RouteTarget::LocalPool(p) if p == &lease.target_name)
                            })
                            .skip(1)
                            .collect();
                        if remaining.is_empty() {
                            return pool_state_error(
                                PoolAdmissionState::ContextOverflow,
                                ctx.request_id,
                            );
                        }
                        self.walk_steps(
                            runtime,
                            request,
                            plan,
                            &remaining,
                            ctx,
                            Some(&lease.lease_id),
                            now,
                        )
                        .await
                    }
                    StepOutcome::Rejected(rejection) => {
                        rejection.into_response(ctx.request_id, now)
                    }
                    StepOutcome::FallForward(Some(rejection)) => {
                        rejection.into_response(ctx.request_id, now)
                    }
                    StepOutcome::FallForward(None) => error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "pinned local session target failed before commitment",
                        "upstream_error",
                        "session_target_unavailable",
                        ctx.request_id,
                    ),
                }
            }
            "provider" => {
                let outcome = self
                    .provider_step(
                        runtime,
                        request,
                        plan,
                        &lease.target_name,
                        false,
                        ctx,
                        Some(lease),
                        now,
                    )
                    .await;
                match outcome {
                    StepOutcome::Committed(response) => *response,
                    StepOutcome::Rejected(rejection) => {
                        rejection.into_response(ctx.request_id, now)
                    }
                    StepOutcome::FallForward(Some(rejection)) => {
                        rejection.into_response(ctx.request_id, now)
                    }
                    StepOutcome::FallForward(None) => error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "pinned provider target failed before commitment",
                        "upstream_error",
                        "session_target_unavailable",
                        ctx.request_id,
                    ),
                }
            }
            _ => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "persisted lease contains an invalid target kind",
                "upstream_error",
                "invalid_lease_state",
                ctx.request_id,
            ),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "walking ordered route steps threads runtime, plan, caller context, and optional lease rebind"
    )]
    async fn walk_steps(
        &self,
        runtime: &LiveRuntime,
        request: &GatewayRequest,
        plan: &RoutePlan,
        steps: &[RouteTarget],
        ctx: &DispatchContext<'_>,
        rebind_lease_id: Option<&str>,
        now: i64,
    ) -> Response<Body> {
        let step_ctx = DispatchContext {
            skip_implicit_lease: rebind_lease_id.is_some(),
            ..*ctx
        };
        let mut governing: Option<StepRejection> = None;
        for (index, step) in steps.iter().enumerate() {
            let has_more = index + 1 < steps.len();
            let outcome = match step {
                RouteTarget::LocalPool(pool) => {
                    self.local_step(
                        runtime, request, plan, pool, has_more, &step_ctx, None, None, false,
                    )
                    .await
                }
                RouteTarget::Provider(provider) => {
                    self.provider_step(
                        runtime, request, plan, provider, has_more, &step_ctx, None, now,
                    )
                    .await
                }
            };
            match outcome {
                StepOutcome::Committed(response) => {
                    if let Some(lease_id) = rebind_lease_id {
                        let _ =
                            self.rebind_from_response_headers(runtime, lease_id, &response, now);
                    }
                    return *response;
                }
                StepOutcome::FallForward(rejection) => {
                    if let Some(rejection) = rejection {
                        governing = Some(StepRejection::governing(governing, rejection));
                    }
                }
                StepOutcome::Rejected(rejection) => {
                    return StepRejection::governing(governing, rejection)
                        .into_response(ctx.request_id, now);
                }
            }
        }

        if let Some(rejection) = governing {
            return rejection.into_response(ctx.request_id, now);
        }

        error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "no eligible route target is available",
            "upstream_error",
            "no_eligible_target",
            ctx.request_id,
        )
    }

    fn rebind_from_response_headers(
        &self,
        runtime: &LiveRuntime,
        lease_id: &str,
        response: &Response<Body>,
        now: i64,
    ) -> Result<(), ()> {
        let target = response
            .headers()
            .get(super::TARGET_HEADER)
            .and_then(|v| v.to_str().ok())
            .ok_or(())?;
        let (kind, name) = target.split_once(':').ok_or(())?;
        let member = response
            .headers()
            .get(super::MEMBER_HEADER)
            .and_then(|v| v.to_str().ok());
        let (model, revision, group) = match kind {
            "pool" => {
                let pool = runtime.config.local_pools.get(name).ok_or(())?;
                let group = member.and_then(|m| {
                    pool.members
                        .iter()
                        .find(|cfg| cfg.name == m)
                        .and_then(|cfg| cfg.resource_group.as_deref())
                });
                (
                    pool.model.as_str(),
                    Some(pool.model_revision.as_str()),
                    group,
                )
            }
            "provider" => {
                let prov = runtime.config.providers.get(name).ok_or(())?;
                (prov.model.as_str(), None, None)
            }
            _ => return Err(()),
        };
        let _ = self.store.rebind_lease_target(&RebindLeaseTarget {
            lease_id,
            target_kind: kind,
            target_name: name,
            member_name: member,
            resource_group: group,
            model,
            model_revision: revision,
            now_secs: now,
        });
        Ok(())
    }

    /// Order targets within each tier using the tier's deterministic strategy.
    pub(super) fn order_plan_targets(
        &self,
        runtime: &LiveRuntime,
        plan: &RoutePlan,
        now: i64,
    ) -> Vec<RouteTarget> {
        // Fast path: skip all SQLite/cache queries when no tier requires dynamic ordering.
        if !plan.tiers.iter().any(tier_needs_dynamic_order) {
            return plan.flattened_targets();
        }

        let active_lanes = self.store.active_lease_counts(now).unwrap_or_default();
        let scores: BTreeMap<&str, (f64, f64)> = self.store.with_control_cache(|cache| {
            let mut map = BTreeMap::new();
            for tier in &plan.tiers {
                if !tier_needs_dynamic_order(tier) {
                    continue;
                }
                for target in &tier.targets {
                    if let RouteTarget::Provider(name) = target
                        && !map.contains_key(name.as_str())
                        && let Some(cfg) = runtime.config.providers.get(name)
                    {
                        let status = evaluate_provider_decision(
                            cfg,
                            cache.quota_windows(name),
                            cache.active_provider_cooldown(name, now),
                            cache.active_override(name, now),
                            now,
                        );
                        map.insert(
                            name.as_str(),
                            (status.min_headroom_pct, status.soonest_reset_score),
                        );
                    }
                }
            }
            map
        });

        let mut ordered = Vec::new();
        for tier in &plan.tiers {
            if !tier_needs_dynamic_order(tier) {
                ordered.extend(tier.targets.iter().cloned());
                continue;
            }
            // Precompute sort keys once per target (`O(N)`) instead of formatting inside the comparator.
            let mut keyed: Vec<(f64, f64, usize, usize, RouteTarget)> = tier
                .targets
                .iter()
                .enumerate()
                .map(|(index, target)| {
                    let (headroom, urgency) = match target {
                        RouteTarget::Provider(name) => {
                            scores.get(name.as_str()).copied().unwrap_or((100.0, 100.0))
                        }
                        RouteTarget::LocalPool(_) => (100.0, 100.0),
                    };
                    let lanes = active_lanes.get(&target.key()).copied().unwrap_or(0);
                    (headroom, urgency, lanes, index, target.clone())
                })
                .collect();
            match tier.strategy {
                TierStrategy::Ordered => {}
                TierStrategy::MostHeadroom => {
                    keyed.sort_by(|a, b| {
                        b.0.total_cmp(&a.0)
                            .then_with(|| a.2.cmp(&b.2))
                            .then_with(|| a.3.cmp(&b.3))
                    });
                }
                TierStrategy::SoonestResetHeadroom => {
                    keyed.sort_by(|a, b| {
                        b.1.total_cmp(&a.1)
                            .then_with(|| a.2.cmp(&b.2))
                            .then_with(|| a.3.cmp(&b.3))
                    });
                }
                TierStrategy::LeastLanes => {
                    keyed.sort_by(|a, b| {
                        a.2.cmp(&b.2)
                            .then_with(|| b.0.total_cmp(&a.0))
                            .then_with(|| a.3.cmp(&b.3))
                    });
                }
            }
            ordered.extend(keyed.into_iter().map(|(_, _, _, _, target)| target));
        }
        ordered
    }

    pub(super) fn rollback_implicit_lease(&self, lease_id: &Option<String>) {
        if let Some(id) = lease_id {
            let _ = self.store.release_lease(id, now_epoch_secs(), None);
        }
    }
}

pub(super) fn tier_needs_dynamic_order(tier: &crate::gateway::fabric::RouteTier) -> bool {
    tier.strategy != TierStrategy::Ordered && tier.targets.len() > 1
}

pub(super) fn handle_pool_rejection(
    runtime: &LiveRuntime,
    plan: &RoutePlan,
    pool_name: &str,
    state: PoolAdmissionState,
    has_more: bool,
    request_id: &str,
) -> StepOutcome {
    let rejection = StepRejection::Pool(state);
    if let Some(trigger) =
        fallback_trigger(state).filter(|trigger| plan.may_fall_forward(has_more, *trigger))
    {
        runtime.metrics.record_pool_fallback(pool_name, trigger);
        tracing::warn!(
            request_id,
            route = plan.model.as_str(),
            pool = pool_name,
            state = pool_state_label(state),
            trigger = fallback_trigger_label(trigger),
            "v4 local pool rejected the request; spilling to the next route step"
        );
        return StepOutcome::FallForward(Some(rejection));
    }
    StepOutcome::Rejected(rejection)
}

pub(super) fn handle_provider_rejection(
    runtime: &LiveRuntime,
    plan: &RoutePlan,
    provider_name: &str,
    state: ProviderAdmissionState,
    reset_at: Option<i64>,
    has_more: bool,
    request_id: &str,
) -> StepOutcome {
    let rejection = StepRejection::Provider { state, reset_at };
    if let Some(trigger) =
        provider_fallback_trigger(state).filter(|trigger| plan.may_fall_forward(has_more, *trigger))
    {
        runtime.metrics.record_fallback(provider_name, trigger);
        tracing::warn!(
            request_id,
            route = plan.model.as_str(),
            provider = provider_name,
            trigger = fallback_trigger_label(trigger),
            "v4 provider rejected the request; spilling to the next route step"
        );
        return StepOutcome::FallForward(Some(rejection));
    }
    StepOutcome::Rejected(rejection)
}

pub(super) fn commit(response: Response<Body>) -> StepOutcome {
    StepOutcome::Committed(Box::new(response))
}
