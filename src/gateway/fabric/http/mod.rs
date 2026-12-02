//! Axum HTTP surface for the v4 inference and capacity-control fabric.

mod control;

use super::http_support::{
    MetadataAuthorizationError, metadata_authorization_error as build_metadata_authorization_error,
    security_headers,
};
use super::metrics::{PROVIDER_RUNTIME, provider_state};
use super::{
    FABRIC_CONFIG_VERSION, FabricGatewayService, FabricUpstreamTransport, PoolAdmissionState,
};
use crate::gateway::{auth::ClientRole, request::InboundProtocol};
use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, Request, Response, StatusCode, header::CONTENT_TYPE},
    middleware,
    response::IntoResponse,
    routing::{delete, get, post, put},
};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use uuid::Uuid;

/// Build the authenticated OpenAI-, Anthropic-, and control-plane v4 application.
pub fn fabric_gateway_app<T>(service: FabricGatewayService<T>) -> Router
where
    T: FabricUpstreamTransport + 'static,
{
    let state = Arc::new(service);
    fabric_gateway_app_from_arc(state)
}

/// Build the router from a shared service handle (used by `main.rs` so `SIGHUP` can reload it).
pub fn fabric_gateway_app_from_arc<T>(state: Arc<FabricGatewayService<T>>) -> Router
where
    T: FabricUpstreamTransport + 'static,
{
    Router::new()
        // Inference data plane
        .route("/v1/chat/completions", post(chat::<T>))
        .route("/v1/messages", post(anthropic_messages::<T>))
        .route("/v1/responses", post(open_ai_responses::<T>))
        .route("/v1/models", get(models::<T>))
        // Control plane (orchestrator+)
        .route(
            "/v1/leases",
            post(control::acquire_lease::<T>).get(control::list_leases::<T>),
        )
        .route(
            "/v1/leases/{id}",
            get(control::get_lease::<T>).delete(control::release_lease::<T>),
        )
        .route(
            "/v1/leases/{id}/heartbeat",
            post(control::heartbeat_lease::<T>),
        )
        .route("/v1/budget", get(control::budget::<T>))
        .route("/v1/usage", get(control::usage::<T>))
        .route("/v1/providers/{name}/quota", put(control::push_quota::<T>))
        // Admin plane
        .route(
            "/v1/providers/{name}/override",
            put(control::set_override::<T>).delete(control::clear_override::<T>),
        )
        .route(
            "/v1/providers/{name}/cooldown",
            delete(control::clear_cooldown::<T>),
        )
        .route("/v1/admin/reload", post(control::reload_config::<T>))
        .route("/metrics", get(metrics::<T>))
        // Health
        .route("/health/live", get(liveness))
        .route("/health/ready", get(readiness::<T>))
        .route("/health", get(readiness::<T>))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

async fn chat<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    request: Request<Body>,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    service
        .handle_http_inference(request, InboundProtocol::ChatCompletions)
        .await
}

async fn anthropic_messages<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    request: Request<Body>,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    service
        .handle_http_inference(request, InboundProtocol::AnthropicMessages)
        .await
}

async fn open_ai_responses<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    request: Request<Body>,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    service
        .handle_http_inference(request, InboundProtocol::OpenAiResponses)
        .await
}

async fn models<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    headers: HeaderMap,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    let client = match service.authorize_role(&headers, ClientRole::Inference) {
        Ok(client) => client,
        Err(error) => return metadata_authorization_error(error),
    };
    let data = service
        .client_model_ids(&client)
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "created": 0,
                "owned_by": "octoroute"
            })
        })
        .collect::<Vec<_>>();
    Json(json!({"object": "list", "data": data})).into_response()
}

async fn liveness() -> Response<Body> {
    Json(json!({"status": "ok", "config_version": FABRIC_CONFIG_VERSION})).into_response()
}

async fn readiness<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    headers: HeaderMap,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    let readiness = service.cached_readiness().await;
    let ready = readiness.is_ready();
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let status_label = if !ready {
        "not_ready"
    } else if readiness.is_degraded() {
        "degraded"
    } else {
        "ready"
    };
    let mut body = Map::from_iter([
        (
            "status".to_string(),
            Value::String(status_label.to_string()),
        ),
        ("config_version".to_string(), json!(FABRIC_CONFIG_VERSION)),
    ]);
    if service
        .check_role(&headers, ClientRole::Orchestrator)
        .is_ok()
    {
        body.insert(
            "pools".to_string(),
            Value::Object(
                readiness
                    .pools()
                    .iter()
                    .map(|(name, state)| {
                        (name.clone(), Value::String(pool_state(*state).to_string()))
                    })
                    .collect(),
            ),
        );
        body.insert(
            "providers".to_string(),
            Value::Object(
                readiness
                    .providers()
                    .iter()
                    .map(|(name, state)| {
                        (
                            name.clone(),
                            Value::String(provider_state(*state).to_string()),
                        )
                    })
                    .collect(),
            ),
        );
        body.insert(
            "provider_runtime".to_string(),
            Value::String(PROVIDER_RUNTIME.to_string()),
        );
    }
    (status, Json(Value::Object(body))).into_response()
}

async fn metrics<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    headers: HeaderMap,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Admin) {
        return metadata_authorization_error(error);
    }
    let mut response = Response::new(Body::from(service.metrics_text()));
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    response
}

pub(super) fn metadata_authorization_error(error: MetadataAuthorizationError) -> Response<Body> {
    build_metadata_authorization_error(error, &Uuid::new_v4().to_string())
}

fn pool_state(state: PoolAdmissionState) -> &'static str {
    match state {
        PoolAdmissionState::Ready => "ready",
        PoolAdmissionState::Disabled => "disabled",
        PoolAdmissionState::Busy => "busy",
        PoolAdmissionState::Unhealthy => "unavailable",
        PoolAdmissionState::TokenCountUnavailable => "token_count_unavailable",
        PoolAdmissionState::Unauthenticated => "unauthenticated",
        PoolAdmissionState::Incompatible | PoolAdmissionState::ContextOverflow => "unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn liveness_returns_the_exact_v4_payload() {
        let response = liveness().await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE),
            Some(&HeaderValue::from_static("application/json"))
        );
        let body = to_bytes(response.into_body(), 1024)
            .await
            .expect("liveness body");
        assert_eq!(
            serde_json::from_slice::<Value>(&body).expect("liveness JSON"),
            json!({"status": "ok", "config_version": 4})
        );
    }

    #[test]
    fn every_pool_admission_state_has_the_exact_readiness_label() {
        for (state, expected) in [
            (PoolAdmissionState::Ready, "ready"),
            (PoolAdmissionState::Disabled, "disabled"),
            (PoolAdmissionState::Busy, "busy"),
            (PoolAdmissionState::Unhealthy, "unavailable"),
            (
                PoolAdmissionState::TokenCountUnavailable,
                "token_count_unavailable",
            ),
            (PoolAdmissionState::Unauthenticated, "unauthenticated"),
            (PoolAdmissionState::Incompatible, "unavailable"),
            (PoolAdmissionState::ContextOverflow, "unavailable"),
        ] {
            assert_eq!(pool_state(state), expected, "{state:?}");
        }
    }
}
