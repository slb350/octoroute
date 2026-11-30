//! Shared HTTP limits, per-client rate limiting, error bodies, and response hardening.

use axum::{
    Json,
    body::{Body, BodyDataStream},
    http::{
        HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode, header::WWW_AUTHENTICATE,
    },
    middleware::Next,
    response::IntoResponse,
};
use futures_core::Stream;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    pin::Pin,
    sync::Mutex,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

pub(super) const REQUEST_ID_HEADER: &str = "x-request-id";
pub(super) const OCTOROUTE_REQUEST_ID_HEADER: &str = "x-octoroute-request-id";

/// Authentication, authorization, and header-bound failures for protected routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MetadataAuthorizationError {
    HeadersTooLarge,
    Unauthorized,
    Forbidden,
}

pub(super) fn header_bytes(headers: &HeaderMap) -> usize {
    headers.iter().fold(0usize, |total, (name, value)| {
        total
            .saturating_add(name.as_str().len())
            .saturating_add(value.as_bytes().len())
            .saturating_add(4)
    })
}

pub(super) fn hold_response_guard(
    response: Response<Body>,
    guard: OwnedSemaphorePermit,
) -> Response<Body> {
    let (parts, body) = response.into_parts();
    let stream = GuardedResponseBody {
        inner: body.into_data_stream(),
        _guard: guard,
    };
    Response::from_parts(parts, Body::from_stream(stream))
}

struct GuardedResponseBody {
    inner: BodyDataStream,
    _guard: OwnedSemaphorePermit,
}

impl Stream for GuardedResponseBody {
    type Item = Result<bytes::Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(context)
    }
}

/// Fixed-window request limiter.
pub(super) struct FixedWindowRateLimiter {
    limit: u32,
    state: Mutex<RateWindow>,
}

struct RateWindow {
    started: Instant,
    requests: u32,
}

impl FixedWindowRateLimiter {
    pub(super) fn new(limit: u32) -> Self {
        Self {
            limit,
            state: Mutex::new(RateWindow {
                started: Instant::now(),
                requests: 0,
            }),
        }
    }

    pub(super) fn allow(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.started.elapsed() >= Duration::from_secs(60) {
            state.started = Instant::now();
            state.requests = 0;
        }
        if state.requests >= self.limit {
            false
        } else {
            state.requests += 1;
            true
        }
    }
}

/// Per-client fixed-window rate limiters keyed by validated client name.
pub(super) struct ClientRateLimiters {
    limiters: BTreeMap<String, FixedWindowRateLimiter>,
}

impl ClientRateLimiters {
    pub(super) fn new(clients: &[(String, u32)]) -> Self {
        let limiters = clients
            .iter()
            .map(|(name, rpm)| (name.clone(), FixedWindowRateLimiter::new(*rpm)))
            .collect();
        Self { limiters }
    }

    pub(super) fn allow(&self, client_name: &str) -> bool {
        self.limiters
            .get(client_name)
            .is_some_and(FixedWindowRateLimiter::allow)
    }
}

pub(super) fn metadata_authorization_error(
    error: MetadataAuthorizationError,
    request_id: &str,
) -> Response<Body> {
    let (status, message, error_type, code) = match error {
        MetadataAuthorizationError::HeadersTooLarge => (
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "request headers exceed the configured size limit",
            "invalid_request_error",
            "headers_too_large",
        ),
        MetadataAuthorizationError::Unauthorized => (
            StatusCode::UNAUTHORIZED,
            "bearer authentication failed",
            "authentication_error",
            "authentication_error",
        ),
        MetadataAuthorizationError::Forbidden => (
            StatusCode::FORBIDDEN,
            "credential role is not permitted for this operation",
            "permission_error",
            "insufficient_role",
        ),
    };
    let mut response = error_response(status, message, error_type, code, request_id);
    if error == MetadataAuthorizationError::Unauthorized {
        response
            .headers_mut()
            .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    response
}

pub(super) fn error_response(
    status: StatusCode,
    message: &str,
    error_type: &str,
    code: &str,
    request_id: &str,
) -> Response<Body> {
    #[derive(Serialize)]
    struct ErrorEnvelope<'a> {
        error: ErrorBody<'a>,
    }
    #[derive(Serialize)]
    struct ErrorBody<'a> {
        message: &'a str,
        #[serde(rename = "type")]
        error_type: &'a str,
        code: &'a str,
    }
    let mut response = (
        status,
        Json(ErrorEnvelope {
            error: ErrorBody {
                message,
                error_type,
                code,
            },
        }),
    )
        .into_response();
    insert_header(response.headers_mut(), REQUEST_ID_HEADER, request_id);
    insert_header(
        response.headers_mut(),
        OCTOROUTE_REQUEST_ID_HEADER,
        request_id,
    );
    response
}

pub(super) fn rate_limit_response(message: &str, code: &str, request_id: &str) -> Response<Body> {
    let mut response = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        message,
        "rate_limit_error",
        code,
        request_id,
    );
    response
        .headers_mut()
        .insert("retry-after", HeaderValue::from_static("60"));
    response
}

pub(super) fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    match HeaderValue::from_str(value) {
        Ok(value) => {
            headers.insert(HeaderName::from_static(name), value);
        }
        Err(_) => tracing::warn!(header = name, "refusing to set an invalid response header"),
    }
}

pub(super) async fn security_headers(request: Request<Body>, next: Next) -> Response<Body> {
    let mut response = next.run(request).await;
    let gateway_request_id = response
        .headers()
        .get(OCTOROUTE_REQUEST_ID_HEADER)
        .cloned()
        .unwrap_or_else(|| {
            HeaderValue::from_str(&Uuid::new_v4().to_string()).expect("UUID is a valid header")
        });
    if !response.headers().contains_key(OCTOROUTE_REQUEST_ID_HEADER) {
        response
            .headers_mut()
            .insert(OCTOROUTE_REQUEST_ID_HEADER, gateway_request_id.clone());
    }
    if !response.headers().contains_key(REQUEST_ID_HEADER) {
        response
            .headers_mut()
            .insert(REQUEST_ID_HEADER, gateway_request_id);
    }
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=(), payment=()",
        ),
        (
            "content-security-policy",
            "default-src 'none'; frame-ancestors 'none'",
        ),
    ] {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};
    use tower::ServiceExt as _;

    async fn response_with_distinct_request_ids() -> Response<Body> {
        let mut response = Response::new(Body::empty());
        response.headers_mut().insert(
            OCTOROUTE_REQUEST_ID_HEADER,
            HeaderValue::from_static("gateway-id"),
        );
        response.headers_mut().insert(
            REQUEST_ID_HEADER,
            HeaderValue::from_static("application-id"),
        );
        response
    }

    #[tokio::test]
    async fn security_headers_generate_matching_request_ids_when_both_are_absent() {
        let app = Router::new()
            .route("/", get(|| async { Response::new(Body::empty()) }))
            .layer(axum::middleware::from_fn(security_headers));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        let gateway_id = response
            .headers()
            .get(OCTOROUTE_REQUEST_ID_HEADER)
            .expect("gateway request id");
        assert_eq!(response.headers().get(REQUEST_ID_HEADER), Some(gateway_id));
        Uuid::parse_str(gateway_id.to_str().expect("ASCII request id")).expect("UUID request id");
    }

    #[tokio::test]
    async fn security_headers_preserve_an_existing_application_request_id() {
        let app = Router::new()
            .route("/", get(response_with_distinct_request_ids))
            .layer(axum::middleware::from_fn(security_headers));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(
            response.headers().get(OCTOROUTE_REQUEST_ID_HEADER),
            Some(&HeaderValue::from_static("gateway-id"))
        );
        assert_eq!(
            response.headers().get(REQUEST_ID_HEADER),
            Some(&HeaderValue::from_static("application-id"))
        );
    }

    #[test]
    fn an_invalid_header_value_is_dropped_rather_than_panicking() {
        let mut headers = HeaderMap::new();
        insert_header(&mut headers, REQUEST_ID_HEADER, "line-one\nline-two");
        assert!(headers.get(REQUEST_ID_HEADER).is_none());

        insert_header(&mut headers, REQUEST_ID_HEADER, "request-1");
        assert_eq!(headers.get(REQUEST_ID_HEADER).expect("header"), "request-1");
    }

    #[test]
    fn per_client_rate_limiters_isolate_clients() {
        let limiters = ClientRateLimiters::new(&[("a".to_string(), 1), ("b".to_string(), 2)]);
        assert!(limiters.allow("a"));
        assert!(!limiters.allow("a"));
        assert!(limiters.allow("b"));
        assert!(limiters.allow("b"));
        assert!(!limiters.allow("b"));
        assert!(!limiters.allow("unknown"));
    }
}
