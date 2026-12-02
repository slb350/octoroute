//! Control-plane and admin HTTP handlers (leases, budget, usage, quota, overrides, reload).

use super::metadata_authorization_error;
use crate::gateway::{
    auth::ClientRole,
    fabric::{
        FABRIC_CONFIG_VERSION, FabricGatewayService, FabricUpstreamTransport,
        http_support::{error_response, insert_header},
        quota::QuotaPushPayload,
        service::control::{
            AcquireLeasePayload, ControlError, HeartbeatLeasePayload, ReleaseLeasePayload,
            SetOverridePayload,
        },
        state::UsageFilter,
        time_util::{format_rfc3339_utc, now_epoch_secs, parse_rfc3339_utc},
    },
};
use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, Response, StatusCode},
    response::IntoResponse,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;

const MAX_CONTROL_BODY_BYTES: usize = 65_536; // 64 KiB

pub(super) async fn acquire_lease<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    headers: HeaderMap,
    body: Body,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    let client = match service.authorize_role(&headers, ClientRole::Orchestrator) {
        Ok(client) => client,
        Err(error) => return metadata_authorization_error(error),
    };
    let payload: AcquireLeasePayload = match read_json_body(body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match service.acquire_lease(&client, payload).await {
        Ok(lease) => (StatusCode::CREATED, Json(lease)).into_response(),
        Err(error) => control_error_response(error),
    }
}

pub(super) async fn list_leases<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    headers: HeaderMap,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Orchestrator) {
        return metadata_authorization_error(error);
    }
    match service.list_leases() {
        Ok(leases) => Json(json!({ "leases": leases })).into_response(),
        Err(error) => control_error_response(error),
    }
}

pub(super) async fn get_lease<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Orchestrator) {
        return metadata_authorization_error(error);
    }
    match service.get_lease(&id) {
        Ok(lease) => Json(lease).into_response(),
        Err(error) => control_error_response(error),
    }
}

pub(super) async fn heartbeat_lease<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Orchestrator) {
        return metadata_authorization_error(error);
    }
    let payload: HeartbeatLeasePayload = match read_optional_json_body(body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match service.heartbeat_lease(&id, payload) {
        Ok(lease) => Json(lease).into_response(),
        Err(error) => control_error_response(error),
    }
}

pub(super) async fn release_lease<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Orchestrator) {
        return metadata_authorization_error(error);
    }
    let payload: ReleaseLeasePayload = match read_optional_json_body(body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match service.release_lease(&id, payload) {
        Ok(lease) => Json(lease).into_response(),
        Err(error) => control_error_response(error),
    }
}

pub(super) async fn budget<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    headers: HeaderMap,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Orchestrator) {
        return metadata_authorization_error(error);
    }
    Json(service.budget_snapshot()).into_response()
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct UsageQueryParams {
    client: Option<String>,
    route: Option<String>,
    job_id: Option<String>,
    lease_id: Option<String>,
    target: Option<String>,
    since: Option<String>,
    until: Option<String>,
}

pub(super) async fn usage<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    Query(query): Query<UsageQueryParams>,
    headers: HeaderMap,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Orchestrator) {
        return metadata_authorization_error(error);
    }
    let since =
        match parse_query_timestamp(query.since.as_deref(), "since", "invalid_since_timestamp") {
            Ok(ts) => ts,
            Err(response) => return *response,
        };
    let until =
        match parse_query_timestamp(query.until.as_deref(), "until", "invalid_until_timestamp") {
            Ok(ts) => ts,
            Err(response) => return *response,
        };
    match service.query_usage(UsageFilter {
        client: query.client,
        route: query.route,
        job_id: query.job_id,
        lease_id: query.lease_id,
        target: query.target,
        since,
        until,
    }) {
        Ok(summary) => Json(summary).into_response(),
        Err(error) => control_error_response(error),
    }
}

fn parse_query_timestamp(
    raw: Option<&str>,
    param: &str,
    code: &'static str,
) -> Result<Option<i64>, Box<Response<Body>>> {
    raw.map(|value| {
        parse_rfc3339_utc(value).ok_or_else(|| {
            Box::new(error_response(
                StatusCode::BAD_REQUEST,
                &format!("`{param}` must be a valid RFC 3339 timestamp"),
                "invalid_request_error",
                code,
                &Uuid::new_v4().to_string(),
            ))
        })
    })
    .transpose()
}

pub(super) async fn push_quota<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Orchestrator) {
        return metadata_authorization_error(error);
    }
    let payload: QuotaPushPayload = match read_json_body(body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match service.push_provider_quota(&name, payload) {
        Ok(updated) => {
            Json(json!({ "provider": name, "windows_updated": updated })).into_response()
        }
        Err(error) => control_error_response(error),
    }
}

pub(super) async fn set_override<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Admin) {
        return metadata_authorization_error(error);
    }
    let payload: SetOverridePayload = match read_json_body(body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match service.set_provider_override(&name, payload) {
        Ok(view) => Json(json!({ "provider": name, "override": view })).into_response(),
        Err(error) => control_error_response(error),
    }
}

pub(super) async fn clear_override<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Admin) {
        return metadata_authorization_error(error);
    }
    match service.clear_provider_override(&name) {
        Ok(cleared) => Json(json!({ "provider": name, "cleared": cleared })).into_response(),
        Err(error) => control_error_response(error),
    }
}

pub(super) async fn clear_cooldown<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Admin) {
        return metadata_authorization_error(error);
    }
    match service.clear_provider_cooldown(&name) {
        Ok(cleared) => Json(json!({ "provider": name, "cleared": cleared })).into_response(),
        Err(error) => control_error_response(error),
    }
}

pub(super) async fn reload_config<T>(
    State(service): State<Arc<FabricGatewayService<T>>>,
    headers: HeaderMap,
) -> Response<Body>
where
    T: FabricUpstreamTransport + 'static,
{
    if let Err(error) = service.check_role(&headers, ClientRole::Admin) {
        return metadata_authorization_error(error);
    }
    match service.reload_from_disk() {
        Ok(()) => Json(json!({
            "status": "reloaded",
            "config_version": FABRIC_CONFIG_VERSION
        }))
        .into_response(),
        Err(error) => error_response(
            StatusCode::BAD_REQUEST,
            &error.to_string(),
            "invalid_request_error",
            "reload_failed",
            &Uuid::new_v4().to_string(),
        ),
    }
}

async fn read_control_body_bytes(
    body: Body,
    request_id: &str,
) -> Result<axum::body::Bytes, Response<Body>> {
    axum::body::to_bytes(body, MAX_CONTROL_BODY_BYTES)
        .await
        .map_err(|_| {
            error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "control request body exceeded 64 KiB limit",
                "invalid_request_error",
                "request_too_large",
                request_id,
            )
        })
}

async fn read_json_body<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response<Body>> {
    let request_id = Uuid::new_v4().to_string();
    let bytes = read_control_body_bytes(body, &request_id).await?;
    serde_json::from_slice(&bytes).map_err(|_| {
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid JSON payload for control endpoint",
            "invalid_request_error",
            "invalid_json",
            &request_id,
        )
    })
}

async fn read_optional_json_body<T: serde::de::DeserializeOwned + Default>(
    body: Body,
) -> Result<T, Response<Body>> {
    let request_id = Uuid::new_v4().to_string();
    let bytes = read_control_body_bytes(body, &request_id).await?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes).map_err(|_| {
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid JSON payload for control endpoint",
            "invalid_request_error",
            "invalid_json",
            &request_id,
        )
    })
}

fn control_error_response(error: ControlError) -> Response<Body> {
    let request_id = Uuid::new_v4().to_string();
    let mut response = error_response(
        error.status,
        &error.message,
        error.error_type,
        error.code,
        &request_id,
    );
    if let Some(ts) = error.reset_at {
        let now = now_epoch_secs();
        insert_header(
            response.headers_mut(),
            "x-octoroute-reset-at",
            &format_rfc3339_utc(ts),
        );
        let retry_after = (ts - now).max(1);
        insert_header(
            response.headers_mut(),
            "retry-after",
            &retry_after.to_string(),
        );
    }
    response
}
