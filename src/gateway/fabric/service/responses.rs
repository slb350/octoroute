//! Bounded error responses and v4 gateway response decoration.

use super::{
    DESTINATION_HEADER, FabricGatewayServiceBuildError, MEMBER_HEADER, MODEL_REVISION_HEADER,
    POOL_HEADER, PROVIDER_HEADER, REASON_HEADER, RESET_AT_HEADER, ROUTE_HEADER, SESSION_HEADER,
    TARGET_HEADER, UPSTREAM_HEADER,
};
use crate::gateway::env::Environment;
use crate::gateway::fabric::http_support::{
    OCTOROUTE_REQUEST_ID_HEADER, REQUEST_ID_HEADER, error_response, insert_header,
};
use crate::gateway::fabric::metrics::ProviderResponseOutcome;
use crate::gateway::fabric::time_util::format_rfc3339_utc;
use crate::gateway::fabric::{
    FabricRouteError, FallbackTrigger, PoolAdmissionState, PreparedUpstreamResponse,
    ProviderAdmissionState, ProviderRequestError, RoutePlan,
};
use axum::{
    body::Body,
    http::{Response, StatusCode},
};
use secrecy::{ExposeSecret, SecretString};

pub(super) fn resolve_secret(
    environment: &(impl Environment + ?Sized),
    field: &str,
    name: &str,
) -> Result<SecretString, FabricGatewayServiceBuildError> {
    let value = environment
        .get(name)
        .filter(|value| !value.expose_secret().trim().is_empty())
        .ok_or_else(
            || FabricGatewayServiceBuildError::MissingEnvironmentVariable {
                field: field.to_string(),
                name: name.to_string(),
            },
        )?;
    if !value
        .expose_secret()
        .bytes()
        .all(|byte| (0x21..=0x7e).contains(&byte))
    {
        return Err(FabricGatewayServiceBuildError::InvalidCredential {
            field: field.to_string(),
        });
    }
    Ok(SecretString::from(value))
}

pub(super) fn fallback_trigger(state: PoolAdmissionState) -> Option<FallbackTrigger> {
    match state {
        PoolAdmissionState::Ready => None,
        PoolAdmissionState::Disabled
        | PoolAdmissionState::Unhealthy
        | PoolAdmissionState::TokenCountUnavailable => Some(FallbackTrigger::Unhealthy),
        PoolAdmissionState::Unauthenticated => Some(FallbackTrigger::Unauthenticated),
        PoolAdmissionState::Incompatible => Some(FallbackTrigger::Incompatible),
        PoolAdmissionState::Busy => Some(FallbackTrigger::Busy),
        PoolAdmissionState::ContextOverflow => Some(FallbackTrigger::ContextOverflow),
    }
}

pub(super) fn provider_fallback_trigger(state: ProviderAdmissionState) -> Option<FallbackTrigger> {
    match state {
        ProviderAdmissionState::Ready => None,
        ProviderAdmissionState::Disabled | ProviderAdmissionState::Unavailable => {
            Some(FallbackTrigger::Unhealthy)
        }
        ProviderAdmissionState::Incompatible => Some(FallbackTrigger::Incompatible),
        ProviderAdmissionState::Busy => Some(FallbackTrigger::Busy),
        ProviderAdmissionState::Unauthenticated => Some(FallbackTrigger::Unauthenticated),
        ProviderAdmissionState::BudgetExhausted => Some(FallbackTrigger::BudgetExhausted),
        ProviderAdmissionState::RateLimited => Some(FallbackTrigger::RateLimited),
    }
}

pub(super) fn provider_response_outcome(status: StatusCode) -> ProviderResponseOutcome {
    if status == StatusCode::TOO_MANY_REQUESTS {
        ProviderResponseOutcome::RateLimited
    } else if status.is_server_error() {
        ProviderResponseOutcome::ServerError
    } else if status.is_client_error() {
        ProviderResponseOutcome::ClientError
    } else {
        ProviderResponseOutcome::Success
    }
}

pub(super) fn route_error(error: FabricRouteError, request_id: &str) -> Response<Body> {
    let (status, error_type) = match &error {
        FabricRouteError::UnknownModel(_) | FabricRouteError::ContradictoryPrivacy => {
            (StatusCode::BAD_REQUEST, "invalid_request_error")
        }
        FabricRouteError::NoEligibleTarget => (StatusCode::SERVICE_UNAVAILABLE, "upstream_error"),
    };
    error_response(
        status,
        &error.to_string(),
        error_type,
        "routing_error",
        request_id,
    )
}

pub(super) fn provider_request_error(
    error: &ProviderRequestError,
    request_id: &str,
) -> Response<Body> {
    let (status, error_type, code) = if error.is_client_error() {
        (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "provider_request_invalid",
        )
    } else {
        (
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            "provider_translation_failed",
        )
    };
    error_response(status, &error.to_string(), error_type, code, request_id)
}

pub(super) fn provider_credential_rejected(request_id: &str) -> Response<Body> {
    error_response(
        StatusCode::BAD_GATEWAY,
        "the selected provider rejected the gateway credential",
        "upstream_error",
        "provider_credential_rejected",
        request_id,
    )
}

pub(super) fn local_credential_rejected(request_id: &str) -> Response<Body> {
    error_response(
        StatusCode::BAD_GATEWAY,
        "the selected local worker rejected the gateway credential",
        "upstream_error",
        "local_credential_rejected",
        request_id,
    )
}

pub(super) fn attach_reset_headers(
    mut response: Response<Body>,
    reset_at: Option<i64>,
    now_secs: i64,
) -> Response<Body> {
    if let Some(ts) = reset_at {
        insert_header(
            response.headers_mut(),
            RESET_AT_HEADER,
            &format_rfc3339_utc(ts),
        );
        let retry_after = (ts - now_secs).max(1);
        insert_header(
            response.headers_mut(),
            "retry-after",
            &retry_after.to_string(),
        );
    }
    response
}

pub(super) fn pool_state_error(state: PoolAdmissionState, request_id: &str) -> Response<Body> {
    let (status, message, code) = match state {
        PoolAdmissionState::Ready => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "local admission returned an inconsistent ready state",
            "internal_routing_error",
        ),
        PoolAdmissionState::Disabled => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the selected local pool is disabled",
            "local_pool_disabled",
        ),
        PoolAdmissionState::Incompatible => (
            StatusCode::BAD_REQUEST,
            "the selected local pool does not support this request",
            "local_incompatible",
        ),
        PoolAdmissionState::TokenCountUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the selected local pool could not count input tokens for this request",
            "local_token_count_unavailable",
        ),
        PoolAdmissionState::Busy => (
            StatusCode::SERVICE_UNAVAILABLE,
            "every eligible local member is busy",
            "local_busy",
        ),
        PoolAdmissionState::Unhealthy => (
            StatusCode::SERVICE_UNAVAILABLE,
            "no healthy local member is available",
            "local_unhealthy",
        ),
        PoolAdmissionState::ContextOverflow => (
            StatusCode::BAD_REQUEST,
            "the request exceeds the selected local pool context budget",
            "local_context_overflow",
        ),
        PoolAdmissionState::Unauthenticated => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the selected local pool member rejected or could not supply its credential",
            "local_unauthenticated",
        ),
    };
    let error_type = if status.is_client_error() {
        "invalid_request_error"
    } else {
        "upstream_error"
    };
    error_response(status, message, error_type, code, request_id)
}

pub(super) fn provider_state_error(
    state: ProviderAdmissionState,
    request_id: &str,
    reset_at: Option<i64>,
    now_secs: i64,
) -> Response<Body> {
    let (status, message, error_type, code) = match state {
        ProviderAdmissionState::Ready => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "provider admission returned an inconsistent ready state",
            "upstream_error",
            "internal_routing_error",
        ),
        ProviderAdmissionState::Disabled => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the selected provider is disabled",
            "upstream_error",
            "provider_disabled",
        ),
        ProviderAdmissionState::Incompatible => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the selected provider does not have a compatible runtime adapter",
            "upstream_error",
            "provider_incompatible",
        ),
        ProviderAdmissionState::Busy => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the selected provider is at its concurrency or lane limit",
            "upstream_error",
            "provider_busy",
        ),
        ProviderAdmissionState::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the selected provider is unavailable",
            "upstream_error",
            "provider_unavailable",
        ),
        ProviderAdmissionState::Unauthenticated => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the selected provider rejected or could not supply its credential",
            "upstream_error",
            "provider_unauthenticated",
        ),
        ProviderAdmissionState::BudgetExhausted => (
            StatusCode::TOO_MANY_REQUESTS,
            "the selected provider has reached its configured quota budget or is drained",
            "rate_limit_error",
            "provider_budget_exhausted",
        ),
        ProviderAdmissionState::RateLimited => (
            StatusCode::TOO_MANY_REQUESTS,
            "the selected provider is in an active rate-limit cooldown window",
            "rate_limit_error",
            "provider_rate_limited",
        ),
    };
    let response = error_response(status, message, error_type, code, request_id);
    attach_reset_headers(response, reset_at, now_secs)
}

pub(super) fn decorate_local(
    response: PreparedUpstreamResponse,
    plan: &RoutePlan,
    pool: &str,
    member: &str,
    revision: &str,
    session_id: Option<&str>,
    request_id: &str,
) -> Response<Body> {
    let upstream = format!("{pool}/{member}");
    let mut response = response.into_response();
    insert_header(response.headers_mut(), DESTINATION_HEADER, "local");
    insert_header(response.headers_mut(), REASON_HEADER, "local_pool");
    insert_header(response.headers_mut(), UPSTREAM_HEADER, &upstream);
    insert_header(response.headers_mut(), ROUTE_HEADER, &plan.model);
    insert_header(
        response.headers_mut(),
        TARGET_HEADER,
        &format!("pool:{pool}"),
    );
    insert_header(response.headers_mut(), POOL_HEADER, pool);
    insert_header(response.headers_mut(), MEMBER_HEADER, member);
    insert_header(response.headers_mut(), MODEL_REVISION_HEADER, revision);
    if let Some(session_id) = session_id {
        insert_header(response.headers_mut(), SESSION_HEADER, session_id);
    }
    insert_header(
        response.headers_mut(),
        OCTOROUTE_REQUEST_ID_HEADER,
        request_id,
    );
    if !response.headers().contains_key(REQUEST_ID_HEADER) {
        insert_header(response.headers_mut(), REQUEST_ID_HEADER, request_id);
    }
    tracing::info!(
        request_id,
        route = plan.model.as_str(),
        destination = "local",
        pool,
        member,
        session_id = session_id.unwrap_or(""),
        status = response.status().as_u16(),
        "v4 gateway response committed"
    );
    response
}

pub(super) fn decorate_provider(
    response: PreparedUpstreamResponse,
    plan: &RoutePlan,
    provider: &str,
    model: &str,
    session_id: Option<&str>,
    request_id: &str,
) -> Response<Body> {
    let mut response = response.into_response();
    insert_header(response.headers_mut(), DESTINATION_HEADER, "cloud");
    insert_header(response.headers_mut(), REASON_HEADER, "provider");
    insert_header(response.headers_mut(), UPSTREAM_HEADER, provider);
    insert_header(response.headers_mut(), ROUTE_HEADER, &plan.model);
    insert_header(response.headers_mut(), PROVIDER_HEADER, provider);
    insert_header(
        response.headers_mut(),
        TARGET_HEADER,
        &format!("provider:{provider}"),
    );
    if let Some(session_id) = session_id {
        insert_header(response.headers_mut(), SESSION_HEADER, session_id);
    }
    insert_header(
        response.headers_mut(),
        OCTOROUTE_REQUEST_ID_HEADER,
        request_id,
    );
    if !response.headers().contains_key(REQUEST_ID_HEADER) {
        insert_header(response.headers_mut(), REQUEST_ID_HEADER, request_id);
    }
    tracing::info!(
        request_id,
        route = plan.model.as_str(),
        destination = "cloud",
        provider,
        model,
        session_id = session_id.unwrap_or(""),
        status = response.status().as_u16(),
        "v4 gateway response committed"
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::fabric::{
        PinPolicy, ReasoningEffort, RoutePrivacy, queue::RoutePriority,
        transport::prepared_response_for_test,
    };
    use std::collections::BTreeSet;

    fn gateway_header_names(response: &Response<Body>) -> BTreeSet<String> {
        response
            .headers()
            .keys()
            .map(|name| name.as_str())
            .filter(|name| name.starts_with("x-"))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn agents_md_names_every_gateway_response_header() {
        let plan = RoutePlan {
            model: "auto-route".to_string(),
            privacy: RoutePrivacy::CloudAllowed,
            tiers: Vec::new(),
            pin_policy: PinPolicy::Strict,
            require_lease: false,
            priority: RoutePriority::Normal,
            queue_timeout_ms: None,
            default_reasoning_effort: ReasoningEffort::Medium,
            fallback_on: Default::default(),
        };
        let local = decorate_local(
            prepared_response_for_test(),
            &plan,
            "workers",
            "member-a",
            "rev-1",
            Some("sess-1"),
            "request-1",
        );
        let cloud = decorate_provider(
            prepared_response_for_test(),
            &plan,
            "openrouter",
            "openrouter/auto",
            Some("sess-2"),
            "request-2",
        );
        let rate_err = provider_state_error(
            ProviderAdmissionState::BudgetExhausted,
            "request-3",
            Some(1_800_000_000),
            1_799_999_900,
        );
        let emitted = gateway_header_names(&local)
            .union(&gateway_header_names(&cloud))
            .cloned()
            .collect::<BTreeSet<_>>()
            .union(&gateway_header_names(&rate_err))
            .cloned()
            .collect::<BTreeSet<_>>();

        let agents_md = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("AGENTS.md"),
        )
        .expect("readable AGENTS.md");
        let start = agents_md
            .find("Gateway response headers:")
            .expect("AGENTS.md keeps a gateway response header contract");
        let paragraph = agents_md[start..]
            .lines()
            .take_while(|line| !line.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let documented = paragraph
            .split('`')
            .skip(1)
            .step_by(2)
            .filter(|token| token.starts_with("X-"))
            .map(str::to_lowercase)
            .collect::<BTreeSet<_>>();

        assert_eq!(
            documented, emitted,
            "AGENTS.md must name every gateway response header the service emits"
        );
    }
}
