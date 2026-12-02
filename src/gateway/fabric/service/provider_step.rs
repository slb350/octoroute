//! Provider admission, budget/cooldown gates, reactive 429 memory, and usage tapping.

use super::responses::{
    attach_reset_headers, decorate_provider, provider_credential_rejected, provider_request_error,
    provider_response_outcome,
};
use super::routing::{
    DispatchContext, StepOutcome, StepRejection, commit, handle_provider_rejection,
};
use super::{FabricGatewayService, FabricUpstreamTransport, LiveRuntime};
use crate::gateway::{
    fabric::{
        FallbackTrigger, ProviderAdmissionOutcome, ProviderAdmissionState, RoutePlan,
        http_support::error_response,
        metrics::ProviderResponseOutcome,
        provider::is_upstream_credential_rejection,
        quota::{BudgetDecision, evaluate_provider_decision},
        state::{LeaseAcquireError, LeaseMode, LeaseRecord, NewLeaseRequest},
        time_util::parse_rate_limit_cooldown_secs,
        usage_tap::{UsageTapContext, attach_usage_tap},
    },
    request::GatewayRequest,
};
use axum::http::StatusCode;
use std::time::{Duration, Instant};

const MAX_429_COOLDOWN_SECS: u64 = 3_600;

impl<T> FabricGatewayService<T>
where
    T: FabricUpstreamTransport,
{
    #[expect(
        clippy::too_many_arguments,
        reason = "provider admission enforces budget/cooldowns, implicit session leases, 429 memory, and usage tap"
    )]
    pub(super) async fn provider_step(
        &self,
        runtime: &LiveRuntime,
        request: &GatewayRequest,
        plan: &RoutePlan,
        provider_name: &str,
        has_more: bool,
        ctx: &DispatchContext<'_>,
        existing_lease: Option<&LeaseRecord>,
        now: i64,
    ) -> StepOutcome {
        let routing_started = Instant::now();

        // Check persistent budget caps, drain overrides, and active 429 cooldowns BEFORE admission.
        if let Some(provider_cfg) = runtime.config.providers.get(provider_name)
            && provider_cfg.enabled
        {
            let status = self.store.with_control_cache(|cache| {
                evaluate_provider_decision(
                    provider_cfg,
                    cache.quota_windows(provider_name),
                    cache.active_provider_cooldown(provider_name, now),
                    cache.active_override(provider_name, now),
                    now,
                )
            });
            let decision = if existing_lease.is_some() {
                status.pinned_turn
            } else {
                status.new_admission
            };
            match decision {
                BudgetDecision::Allowed => {}
                BudgetDecision::Cooldown { until_ts } => {
                    runtime
                        .metrics
                        .record_routing_latency(routing_started.elapsed());
                    runtime
                        .metrics
                        .record_rejected(provider_name, ProviderAdmissionState::RateLimited);
                    return handle_provider_rejection(
                        runtime,
                        plan,
                        provider_name,
                        ProviderAdmissionState::RateLimited,
                        Some(until_ts),
                        has_more,
                        ctx.request_id,
                    );
                }
                BudgetDecision::BudgetExhausted { reset_at } => {
                    runtime
                        .metrics
                        .record_routing_latency(routing_started.elapsed());
                    runtime
                        .metrics
                        .record_rejected(provider_name, ProviderAdmissionState::BudgetExhausted);
                    return handle_provider_rejection(
                        runtime,
                        plan,
                        provider_name,
                        ProviderAdmissionState::BudgetExhausted,
                        reset_at,
                        has_more,
                        ctx.request_id,
                    );
                }
            }
        }

        let admission = runtime
            .providers
            .try_admit(
                provider_name,
                request,
                plan.default_reasoning_effort,
                plan.priority,
                plan.queue_timeout_ms.map(Duration::from_millis),
                ctx.directives.session_id.as_deref(),
                ctx.directives.anthropic_beta.as_deref(),
            )
            .await;
        runtime
            .metrics
            .record_routing_latency(routing_started.elapsed());
        let outcome = match admission {
            Ok(outcome) => outcome,
            Err(error) => {
                if !error.is_client_error() {
                    runtime
                        .metrics
                        .record_rejected(provider_name, ProviderAdmissionState::Incompatible);
                }
                return commit(provider_request_error(&error, ctx.request_id));
            }
        };

        let lease = match outcome {
            ProviderAdmissionOutcome::Admitted(lease) => lease,
            ProviderAdmissionOutcome::Rejected(state) => {
                runtime.metrics.record_rejected(provider_name, state);
                return handle_provider_rejection(
                    runtime,
                    plan,
                    provider_name,
                    state,
                    None,
                    has_more,
                    ctx.request_id,
                );
            }
        };

        let provider = lease.provider().to_string();
        let model = lease.model().to_string();
        let protocol_label = lease.protocol_label().to_string();

        // Implicit session pinning on Turn 1 for `X-Octoroute-Session`.
        let mut implicit_session_created: Option<String> = None;
        if existing_lease.is_none()
            && !ctx.skip_implicit_lease
            && let Some(session_id) = ctx.directives.session_id.as_deref()
        {
            let target_max = runtime
                .config
                .providers
                .get(&provider)
                .map_or(1, |c| c.max_active_sessions);
            let req = NewLeaseRequest {
                lease_id: session_id.to_string(),
                client_name: ctx.client.name.clone(),
                route: plan.model.clone(),
                mode: LeaseMode::Proxy,
                target_kind: "provider".to_string(),
                target_name: provider.clone(),
                member_name: None,
                resource_group: None,
                model: model.clone(),
                model_revision: None,
                protocol: Some(protocol_label.clone()),
                privacy: plan.privacy.as_str().to_string(),
                job_id: ctx.directives.job_id.clone(),
                now_secs: now,
                ttl_secs: i64::try_from(runtime.config.server.default_lease_ttl_s).unwrap_or(1_800),
                target_max_sessions: target_max,
                member_max_sessions: None,
                group_max_sessions: None,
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
                                existing.target_kind == "provider"
                                    && existing.target_name == provider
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
                Err(LeaseAcquireError::TargetBusy | LeaseAcquireError::ResourceGroupBusy) => {
                    runtime
                        .metrics
                        .record_rejected(&provider, ProviderAdmissionState::Busy);
                    return handle_provider_rejection(
                        runtime,
                        plan,
                        &provider,
                        ProviderAdmissionState::Busy,
                        None,
                        has_more,
                        ctx.request_id,
                    );
                }
                Err(_) => {}
            }
        }

        runtime.metrics.record_admitted(&provider);
        let session_label = existing_lease
            .map(|l| l.lease_id.as_str())
            .or(implicit_session_created.as_deref());

        match self.transport.provider(*lease).await {
            Ok(response) if response.status() == StatusCode::TOO_MANY_REQUESTS => {
                let retry_after =
                    parse_rate_limit_cooldown_secs(response.headers(), now, MAX_429_COOLDOWN_SECS);
                let cooldown_until = self
                    .store
                    .record_429_cooldown(
                        &format!("provider:{provider}"),
                        now,
                        retry_after,
                        "http_429",
                    )
                    .ok()
                    .map(|cd| cd.until_ts);
                runtime
                    .metrics
                    .record_response(&provider, ProviderResponseOutcome::RateLimited);
                if plan.may_fall_forward(has_more, FallbackTrigger::RateLimited) {
                    self.rollback_implicit_lease(&implicit_session_created);
                    runtime
                        .metrics
                        .record_fallback(&provider, FallbackTrigger::RateLimited);
                    drop(response);
                    return StepOutcome::FallForward(Some(StepRejection::Provider {
                        state: ProviderAdmissionState::RateLimited,
                        reset_at: cooldown_until,
                    }));
                }
                let decorated = decorate_provider(
                    response,
                    plan,
                    &provider,
                    &model,
                    session_label,
                    ctx.request_id,
                );
                commit(attach_reset_headers(decorated, cooldown_until, now))
            }
            Ok(response)
                if is_upstream_credential_rejection(response.status())
                    && plan.may_fall_forward(has_more, FallbackTrigger::Unauthenticated) =>
            {
                self.rollback_implicit_lease(&implicit_session_created);
                let status = response.status();
                runtime
                    .metrics
                    .record_response(&provider, provider_response_outcome(status));
                runtime
                    .metrics
                    .record_fallback(&provider, FallbackTrigger::Unauthenticated);
                runtime
                    .providers
                    .record_dispatch_failure(&provider, Some(status))
                    .await;
                drop(response);
                StepOutcome::FallForward(None)
            }
            Ok(response)
                if response.status().is_server_error()
                    && plan.may_fall_forward(has_more, FallbackTrigger::PrecommitFailure) =>
            {
                self.rollback_implicit_lease(&implicit_session_created);
                let status = response.status();
                runtime
                    .metrics
                    .record_response(&provider, ProviderResponseOutcome::ServerError);
                runtime
                    .metrics
                    .record_fallback(&provider, FallbackTrigger::PrecommitFailure);
                runtime
                    .providers
                    .record_dispatch_failure(&provider, Some(status))
                    .await;
                drop(response);
                StepOutcome::FallForward(None)
            }
            Ok(response) => {
                let status = response.status();
                runtime
                    .metrics
                    .record_response(&provider, provider_response_outcome(status));
                if status.is_success() {
                    let _ = self.store.clear_cooldown(&format!("provider:{provider}"));
                }
                let credential_rejected = is_upstream_credential_rejection(status);
                if status.is_server_error() || credential_rejected {
                    runtime
                        .providers
                        .record_dispatch_failure(&provider, Some(status))
                        .await;
                }
                if credential_rejected {
                    self.rollback_implicit_lease(&implicit_session_created);
                    drop(response);
                    return commit(provider_credential_rejected(ctx.request_id));
                }
                let decorated = decorate_provider(
                    response,
                    plan,
                    &provider,
                    &model,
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
                        target_kind: "provider".to_string(),
                        target_name: provider,
                        member_name: None,
                        model,
                        protocol: protocol_label,
                        status_code: status.as_u16(),
                        started_at: ctx.started_at,
                    },
                    self.store.clone(),
                    std::sync::Arc::clone(&runtime.metrics),
                );
                commit(tapped)
            }
            Err(_) => {
                self.rollback_implicit_lease(&implicit_session_created);
                runtime
                    .metrics
                    .record_response(&provider, ProviderResponseOutcome::TransportError);
                runtime
                    .providers
                    .record_dispatch_failure(&provider, None)
                    .await;
                if plan.may_fall_forward(has_more, FallbackTrigger::PrecommitFailure) {
                    runtime
                        .metrics
                        .record_fallback(&provider, FallbackTrigger::PrecommitFailure);
                    return StepOutcome::FallForward(None);
                }
                commit(error_response(
                    StatusCode::BAD_GATEWAY,
                    "provider failed before response commitment",
                    "upstream_error",
                    "provider_upstream_error",
                    ctx.request_id,
                ))
            }
        }
    }
}
