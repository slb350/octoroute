//! Local-pool admission, implicit Turn-1 session pinning, transport dispatch, and usage tapping.

use super::responses::{decorate_local, local_credential_rejected};
use super::routing::{DispatchContext, StepOutcome, commit, handle_pool_rejection};
use super::{FabricGatewayService, FabricUpstreamTransport, LiveRuntime};
use crate::gateway::{
    fabric::{
        FallbackTrigger, PoolAdmissionOutcome, PoolAdmissionState, RoutePlan,
        http_support::error_response,
        local_pool::LocalAdmitOptions,
        provider::is_upstream_credential_rejection,
        state::{LeaseAcquireError, LeaseMode, LeaseRecord, NewLeaseRequest},
        time_util::now_epoch_secs,
        usage_tap::{UsageTapContext, attach_usage_tap},
    },
    request::{GatewayRequest, InboundProtocol},
};
use axum::http::StatusCode;
use std::time::{Duration, Instant};

impl<T> FabricGatewayService<T>
where
    T: FabricUpstreamTransport,
{
    #[expect(
        clippy::too_many_arguments,
        reason = "local admission integrates pool lookup, pinning, replica failover, and usage context"
    )]
    pub(super) async fn local_step(
        &self,
        runtime: &LiveRuntime,
        request: &GatewayRequest,
        plan: &RoutePlan,
        pool_name: &str,
        has_more: bool,
        ctx: &DispatchContext<'_>,
        existing_lease: Option<&LeaseRecord>,
        pinned_member: Option<&str>,
        allow_replica_failover: bool,
    ) -> StepOutcome {
        // Local pools support OpenAI Chat Completions and Anthropic Messages.
        if request.protocol() == InboundProtocol::OpenAiResponses {
            let state = PoolAdmissionState::Incompatible;
            runtime.metrics.record_pool_rejected(pool_name, state);
            return handle_pool_rejection(
                runtime,
                plan,
                pool_name,
                state,
                has_more,
                ctx.request_id,
            );
        }

        let routing_started = Instant::now();
        let Some(pool) = runtime.pools.get(pool_name) else {
            runtime
                .metrics
                .record_routing_latency(routing_started.elapsed());
            let state = PoolAdmissionState::Disabled;
            runtime.metrics.record_pool_rejected(pool_name, state);
            return handle_pool_rejection(
                runtime,
                plan,
                pool_name,
                state,
                has_more,
                ctx.request_id,
            );
        };
        let member_counts = if existing_lease.is_none() && ctx.directives.session_id.is_some() {
            self.store
                .active_pool_member_counts(pool_name, now_epoch_secs())
                .ok()
        } else {
            None
        };
        let options = LocalAdmitOptions {
            priority: plan.priority,
            queue_timeout_override: plan.queue_timeout_ms.map(Duration::from_millis),
            pinned_member,
            allow_replica_failover,
            active_member_sessions: member_counts.as_ref(),
            anthropic_beta: ctx.directives.anthropic_beta.as_deref(),
        };
        let admission = pool.try_admit_with_options(request, options).await;
        runtime
            .metrics
            .record_routing_latency(routing_started.elapsed());
        let outcome = match admission {
            Ok(outcome) => outcome,
            Err(error) => {
                return commit(error_response(
                    StatusCode::BAD_REQUEST,
                    &error.to_string(),
                    "invalid_request_error",
                    "invalid_token_budget",
                    ctx.request_id,
                ));
            }
        };

        let lease = match outcome {
            PoolAdmissionOutcome::Admitted(lease) => lease,
            PoolAdmissionOutcome::Rejected(state) => {
                runtime.metrics.record_pool_rejected(pool_name, state);
                return handle_pool_rejection(
                    runtime,
                    plan,
                    pool_name,
                    state,
                    has_more,
                    ctx.request_id,
                );
            }
        };

        let pool = lease.pool().to_string();
        let member = lease.member().to_string();
        let group = lease.resource_group().map(str::to_string);
        let model = lease.model().to_string();
        let revision = lease.model_revision().to_string();

        // Implicit session pinning on Turn 1 when X-Octoroute-Session is supplied without an active lease.
        let mut implicit_session_created: Option<String> = None;
        if existing_lease.is_none()
            && !ctx.skip_implicit_lease
            && let Some(session_id) = ctx.directives.session_id.as_deref()
        {
            let pool_cfg = runtime.config.local_pools.get(pool_name);
            let target_max = pool_cfg.map_or(1, |c| c.total_max_active_sessions());
            let group_max = group.as_deref().and_then(|g| {
                runtime
                    .config
                    .resource_groups
                    .get(g)
                    .and_then(|rg| rg.max_active_sessions)
            });
            let req = NewLeaseRequest {
                lease_id: session_id.to_string(),
                client_name: ctx.client.name.clone(),
                route: plan.model.clone(),
                mode: LeaseMode::Proxy,
                target_kind: "pool".to_string(),
                target_name: pool.clone(),
                member_name: Some(member.clone()),
                resource_group: group.clone(),
                model: model.clone(),
                model_revision: Some(revision.clone()),
                protocol: Some(request.protocol().as_str().to_string()),
                privacy: plan.privacy.as_str().to_string(),
                job_id: ctx.directives.job_id.clone(),
                now_secs: now_epoch_secs(),
                ttl_secs: i64::try_from(runtime.config.server.default_lease_ttl_s).unwrap_or(1_800),
                target_max_sessions: target_max,
                member_max_sessions: Some(lease.member_max_active_sessions()),
                group_max_sessions: group_max,
            };
            match self.store.try_acquire_lease(&req) {
                Ok(_) => implicit_session_created = Some(session_id.to_string()),
                Err(LeaseAcquireError::DuplicateLease) => {
                    let same_binding =
                        self.store
                            .get_lease(session_id)
                            .ok()
                            .flatten()
                            .is_some_and(|existing| {
                                existing.target_kind == "pool"
                                    && existing.target_name == pool
                                    && existing.member_name.as_deref() == Some(member.as_str())
                            });
                    if !same_binding {
                        return commit(error_response(
                            StatusCode::CONFLICT,
                            "concurrent session turn raced with a different pinned target",
                            "invalid_request_error",
                            "session_target_conflict",
                            ctx.request_id,
                        ));
                    }
                }
                Err(
                    LeaseAcquireError::TargetBusy
                    | LeaseAcquireError::MemberBusy
                    | LeaseAcquireError::ResourceGroupBusy,
                ) => {
                    runtime
                        .metrics
                        .record_pool_rejected(pool_name, PoolAdmissionState::Busy);
                    return handle_pool_rejection(
                        runtime,
                        plan,
                        pool_name,
                        PoolAdmissionState::Busy,
                        has_more,
                        ctx.request_id,
                    );
                }
                Err(_) => {}
            }
        }

        runtime.metrics.record_pool_admitted(pool_name);
        let session_label = existing_lease
            .map(|l| l.lease_id.as_str())
            .or(implicit_session_created.as_deref());

        match self.transport.local(*lease).await {
            Ok(response)
                if is_upstream_credential_rejection(response.status())
                    && plan.may_fall_forward(has_more, FallbackTrigger::Unauthenticated) =>
            {
                self.rollback_implicit_lease(&implicit_session_created);
                runtime
                    .metrics
                    .record_pool_fallback(pool_name, FallbackTrigger::Unauthenticated);
                drop(response);
                StepOutcome::FallForward(None)
            }
            Ok(response) if is_upstream_credential_rejection(response.status()) => {
                self.rollback_implicit_lease(&implicit_session_created);
                drop(response);
                commit(local_credential_rejected(ctx.request_id))
            }
            Ok(response)
                if response.status() == StatusCode::TOO_MANY_REQUESTS
                    && plan.may_fall_forward(has_more, FallbackTrigger::RateLimited) =>
            {
                self.rollback_implicit_lease(&implicit_session_created);
                runtime
                    .metrics
                    .record_pool_fallback(pool_name, FallbackTrigger::RateLimited);
                drop(response);
                StepOutcome::FallForward(None)
            }
            Ok(response)
                if response.status().is_server_error()
                    && plan.may_fall_forward(has_more, FallbackTrigger::PrecommitFailure) =>
            {
                self.rollback_implicit_lease(&implicit_session_created);
                runtime
                    .metrics
                    .record_pool_fallback(pool_name, FallbackTrigger::PrecommitFailure);
                drop(response);
                StepOutcome::FallForward(None)
            }
            Ok(response) => {
                let status_code = response.status().as_u16();
                let decorated = decorate_local(
                    response,
                    plan,
                    &pool,
                    &member,
                    &revision,
                    session_label,
                    ctx.request_id,
                );
                let tapped = attach_usage_tap(
                    decorated,
                    UsageTapContext {
                        client_name: ctx.client.name.clone(),
                        route: plan.model.clone(),
                        lease_id: session_label.map(str::to_string),
                        job_id: existing_lease
                            .and_then(|l| l.job_id.clone())
                            .or_else(|| ctx.directives.job_id.clone()),
                        target_kind: "pool".to_string(),
                        target_name: pool,
                        member_name: Some(member),
                        model,
                        protocol: request.protocol().as_str().to_string(),
                        status_code,
                        started_at: ctx.started_at,
                    },
                    self.store.clone(),
                    std::sync::Arc::clone(&runtime.metrics),
                );
                commit(tapped)
            }
            Err(_) if plan.may_fall_forward(has_more, FallbackTrigger::PrecommitFailure) => {
                self.rollback_implicit_lease(&implicit_session_created);
                runtime
                    .metrics
                    .record_pool_fallback(pool_name, FallbackTrigger::PrecommitFailure);
                StepOutcome::FallForward(None)
            }
            Err(_) => {
                self.rollback_implicit_lease(&implicit_session_created);
                commit(error_response(
                    StatusCode::BAD_GATEWAY,
                    "local upstream failed before response commitment",
                    "upstream_error",
                    "local_upstream_error",
                    ctx.request_id,
                ))
            }
        }
    }
}
