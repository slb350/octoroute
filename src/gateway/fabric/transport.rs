//! Pre-commit transport for local, HTTP-provider, and Codex CLI leases.

use super::{
    PoolLease, ProviderLease,
    anthropic::{self, AnthropicSseTranslator},
    bounded_response::{self, BoundedResponseError},
    codex,
    provider::{
        HttpProviderDispatch, ProviderDispatch, ProviderDispatchHeaders, ProviderHttpAdapter,
        authorize_http, is_upstream_credential_rejection,
    },
};
use crate::gateway::{http_client::authorized, request::InboundProtocol};
use axum::{
    body::Body,
    http::{
        HeaderMap, HeaderName, HeaderValue, Response, StatusCode,
        header::{CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER},
    },
};
use bytes::Bytes;
use futures_core::Stream;
use futures_util::{StreamExt, stream};
use reqwest::Client;
use std::{
    any::Any,
    collections::VecDeque,
    convert::Infallible,
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use thiserror::Error;

const OPENROUTER_TITLE: &str = "x-openrouter-title";
const OPENCODE_SESSION: &str = "x-opencode-session";
pub(super) const MAX_TRANSLATED_RESPONSE_BYTES: usize = 16_777_216;
const MAX_ERROR_RESPONSE_BYTES: usize = 65_536;

/// Type-erased permit guard held through the full upstream response stream lifetime.
pub(crate) struct PermitGuard(#[allow(dead_code)] Box<dyn Any + Send + Sync>);

impl PermitGuard {
    pub(crate) fn new<T: Send + Sync + 'static>(permit: T) -> Self {
        Self(Box::new(permit))
    }
}

/// The two deadlines one upstream attempt is bounded by.
#[derive(Debug, Clone, Copy)]
pub struct UpstreamDeadlines {
    pub total: Duration,
    pub first_byte: Option<Duration>,
}

impl UpstreamDeadlines {
    pub(super) fn new(total_ms: u64, first_byte_ms: Option<u64>) -> Self {
        Self {
            total: Duration::from_millis(total_ms),
            first_byte: first_byte_ms.map(Duration::from_millis),
        }
    }

    pub(super) async fn hold_first_byte<T>(
        self,
        operation: impl Future<Output = Result<T, FabricTransportError>>,
    ) -> Result<T, FabricTransportError> {
        match self.first_byte {
            Some(deadline) => tokio::time::timeout(deadline, operation)
                .await
                .map_err(|_| FabricTransportError::FirstByteTimeout)?,
            None => operation.await,
        }
    }
}

/// Testable v4 transport contract shared by every backend.
pub trait FabricUpstreamTransport: Send + Sync {
    type Error: std::error::Error + Send + Sync + 'static;

    fn local(
        &self,
        lease: PoolLease,
    ) -> impl Future<Output = Result<PreparedUpstreamResponse, Self::Error>> + Send;

    fn provider(
        &self,
        lease: ProviderLease,
    ) -> impl Future<Output = Result<PreparedUpstreamResponse, Self::Error>> + Send;
}

/// Production v4 transport with separate pooled local (CIDR-guarded) and cloud clients.
#[derive(Clone)]
pub struct FabricTransport {
    provider_client: Client,
}

impl FabricTransport {
    /// Build a transport sharing one client (primarily for unit tests).
    #[cfg(test)]
    pub(crate) fn with_client(client: Client) -> Self {
        Self {
            provider_client: client,
        }
    }

    /// Build a transport with a dedicated CIDR-guarded local client and cloud client.
    pub(crate) fn with_clients(_local_client: Client, provider_client: Client) -> Self {
        Self { provider_client }
    }
}

impl FabricUpstreamTransport for FabricTransport {
    type Error = FabricTransportError;

    async fn local(&self, lease: PoolLease) -> Result<PreparedUpstreamResponse, Self::Error> {
        let (
            client,
            target_url,
            api_key,
            request_body,
            protocol,
            anthropic_beta,
            deadlines,
            permits,
        ) = lease.into_transport_parts();
        let mut builder = client
            .post(target_url)
            .timeout(deadlines.total)
            .header(CONTENT_TYPE, "application/json")
            .body(request_body);
        if protocol == InboundProtocol::AnthropicMessages {
            builder = builder.header("anthropic-version", "2023-06-01");
            if let Some(beta) = anthropic_beta.as_deref() {
                builder = builder.header("anthropic-beta", beta);
            }
        }
        let request = authorized(builder, api_key.as_ref())
            .build()
            .map_err(FabricTransportError::BuildRequest)?;
        execute_passthrough(&client, request, deadlines, PermitGuard::new(permits)).await
    }

    async fn provider(
        &self,
        lease: ProviderLease,
    ) -> Result<PreparedUpstreamResponse, Self::Error> {
        let (dispatch, deadlines, permit) = lease.into_transport_parts();
        let guard = PermitGuard::new(permit);
        let operation = async {
            match dispatch {
                ProviderDispatch::Http(dispatch) => {
                    dispatch_http(&self.provider_client, dispatch, deadlines, guard).await
                }
                ProviderDispatch::Codex(request) => {
                    let stream = request.stream;
                    let bytes = deadlines
                        .hold_first_byte(async {
                            codex::execute(request)
                                .await
                                .map_err(|error| FabricTransportError::Codex(Box::new(error)))
                        })
                        .await?;
                    Ok(PreparedUpstreamResponse::from_bytes(
                        StatusCode::OK,
                        if stream {
                            "text/event-stream"
                        } else {
                            "application/json"
                        },
                        bytes,
                        guard,
                    ))
                }
            }
        };
        tokio::time::timeout(deadlines.total, operation)
            .await
            .map_err(|_| FabricTransportError::ProviderTimeout)?
    }
}

async fn dispatch_http(
    client: &Client,
    dispatch: HttpProviderDispatch,
    deadlines: UpstreamDeadlines,
    guard: PermitGuard,
) -> Result<PreparedUpstreamResponse, FabricTransportError> {
    let mut request = client
        .post(dispatch.url)
        .timeout(deadlines.total)
        .header(CONTENT_TYPE, "application/json")
        .body(dispatch.body);
    request = authorize_http(request, &dispatch.api_key, dispatch.adapter.protocol());
    match dispatch.headers {
        ProviderDispatchHeaders::Default => {}
        ProviderDispatchHeaders::OpenRouterAuto => {
            request = request.header(OPENROUTER_TITLE, "Octoroute");
        }
        ProviderDispatchHeaders::OpenCodeGo { session_id } => {
            request = request.header(OPENCODE_SESSION, session_id);
        }
    }
    if let Some(beta) = dispatch.anthropic_beta {
        request = request.header("anthropic-beta", beta);
    }
    let request = request
        .build()
        .map_err(FabricTransportError::BuildRequest)?;
    deadlines
        .hold_first_byte(async {
            let response = client
                .execute(request)
                .await
                .map_err(FabricTransportError::Send)?;
            reject_redirect(&response)?;
            match dispatch.adapter {
                ProviderHttpAdapter::Passthrough(_) => {
                    PendingUpstreamResponse::new(response, guard)
                        .prepare_passthrough()
                        .await
                }
                ProviderHttpAdapter::AnthropicTranslate { stream } => {
                    prepare_anthropic(response, &dispatch.model, stream, guard).await
                }
            }
        })
        .await
}

pub(super) async fn execute_passthrough(
    client: &Client,
    request: reqwest::Request,
    deadlines: UpstreamDeadlines,
    guard: PermitGuard,
) -> Result<PreparedUpstreamResponse, FabricTransportError> {
    deadlines
        .hold_first_byte(async {
            let response = client
                .execute(request)
                .await
                .map_err(FabricTransportError::Send)?;
            reject_redirect(&response)?;
            PendingUpstreamResponse::new(response, guard)
                .prepare_passthrough()
                .await
        })
        .await
}

struct PendingUpstreamResponse {
    response: reqwest::Response,
    guard: PermitGuard,
}

impl PendingUpstreamResponse {
    fn new(response: reqwest::Response, guard: PermitGuard) -> Self {
        Self { response, guard }
    }

    async fn prepare_passthrough(
        mut self,
    ) -> Result<PreparedUpstreamResponse, FabricTransportError> {
        let status = self.response.status();
        let headers = safe_response_headers(self.response.headers());
        let first = self
            .response
            .chunk()
            .await
            .map_err(FabricTransportError::ReadFirstChunk)?;
        let stream = HeldBodyStream {
            first,
            remaining: Box::pin(self.response.bytes_stream()),
            _guard: self.guard,
        };
        let mut response = Response::new(Body::from_stream(stream));
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        Ok(PreparedUpstreamResponse { response })
    }
}

async fn prepare_anthropic(
    response: reqwest::Response,
    model: &str,
    stream: bool,
    guard: PermitGuard,
) -> Result<PreparedUpstreamResponse, FabricTransportError> {
    let status = response.status();
    if !status.is_success() {
        let headers = safe_response_headers(response.headers());
        let code = match status {
            StatusCode::TOO_MANY_REQUESTS => "provider_rate_limited",
            status if is_upstream_credential_rejection(status) => "provider_authentication_failed",
            _ if status.is_server_error() => "provider_server_error",
            _ => "provider_request_failed",
        };
        let upstream = read_bounded(response, MAX_ERROR_RESPONSE_BYTES)
            .await
            .unwrap_or_default();
        let body = anthropic::open_ai_error_body(code, &upstream);
        tracing::warn!(
            status = status.as_u16(),
            code,
            model,
            "anthropic provider returned an error response"
        );
        let mut prepared =
            PreparedUpstreamResponse::from_bytes(status, "application/json", body, guard);
        for (name, value) in &headers {
            if name != CONTENT_TYPE {
                prepared
                    .response
                    .headers_mut()
                    .append(name.clone(), value.clone());
            }
        }
        return Ok(prepared);
    }
    if stream {
        return prepare_anthropic_stream(response, model, guard).await;
    }
    let body = read_bounded(response, MAX_TRANSLATED_RESPONSE_BYTES).await?;
    let body = anthropic::translate_message_response(&body, model)
        .map_err(|_| FabricTransportError::InvalidProviderResponse)?;
    Ok(PreparedUpstreamResponse::from_bytes(
        status,
        "application/json",
        body,
        guard,
    ))
}

#[cfg(test)]
pub(super) async fn prepare_anthropic_for_test(
    response: reqwest::Response,
    model: &str,
    stream: bool,
    guard: PermitGuard,
) -> Result<PreparedUpstreamResponse, FabricTransportError> {
    prepare_anthropic(response, model, stream, guard).await
}

async fn prepare_anthropic_stream(
    response: reqwest::Response,
    model: &str,
    guard: PermitGuard,
) -> Result<PreparedUpstreamResponse, FabricTransportError> {
    let status = response.status();
    let mut headers = safe_response_headers(response.headers());
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    let mut state = AnthropicStreamState {
        upstream: Box::pin(response.bytes_stream()),
        translator: AnthropicSseTranslator::new(model),
        queued: VecDeque::new(),
        finished: false,
        _guard: guard,
    };
    let first = match state.next_output().await {
        Some(Ok(bytes)) => bytes,
        Some(Err(_)) | None => return Err(FabricTransportError::InvalidProviderResponse),
    };
    let remaining = stream::unfold(state, |mut state| async move {
        state.next_output().await.map(|item| (item, state))
    });
    let stream = stream::once(async move { Ok::<_, io::Error>(first) }).chain(remaining);
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(PreparedUpstreamResponse { response })
}

struct AnthropicStreamState {
    upstream: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    translator: AnthropicSseTranslator,
    queued: VecDeque<Bytes>,
    finished: bool,
    _guard: PermitGuard,
}

impl AnthropicStreamState {
    async fn next_output(&mut self) -> Option<Result<Bytes, io::Error>> {
        loop {
            if let Some(bytes) = self.queued.pop_front() {
                return Some(Ok(bytes));
            }
            if self.finished {
                return None;
            }
            match self.upstream.next().await {
                Some(Ok(bytes)) => match self.translator.push(&bytes) {
                    Ok(output) => self.queued.extend(output),
                    Err(_) => {
                        self.finished = true;
                        return Some(Err(io::Error::other("invalid translated provider stream")));
                    }
                },
                Some(Err(_)) => {
                    self.finished = true;
                    return Some(Err(io::Error::other("provider stream failed")));
                }
                None => {
                    self.finished = true;
                    match self.translator.finish() {
                        Ok(output) => self.queued.extend(output),
                        Err(_) => {
                            return Some(Err(io::Error::other(
                                "provider stream ended before completion",
                            )));
                        }
                    }
                }
            }
        }
    }
}

pub(super) async fn read_bounded(
    response: reqwest::Response,
    limit: usize,
) -> Result<Bytes, FabricTransportError> {
    bounded_response::read(response, limit)
        .await
        .map_err(|error| match error {
            BoundedResponseError::Read {
                source,
                after_body: false,
            } => FabricTransportError::ReadFirstChunk(source),
            BoundedResponseError::Read {
                source,
                after_body: true,
            } => FabricTransportError::ReadBody(source),
            BoundedResponseError::TooLarge => FabricTransportError::ProviderResponseTooLarge,
        })
}

/// Client-ready upstream response with safe headers and a held body.
pub struct PreparedUpstreamResponse {
    response: Response<Body>,
}

impl PreparedUpstreamResponse {
    pub fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    pub fn into_response(self) -> Response<Body> {
        self.response
    }

    fn from_bytes(
        status: StatusCode,
        content_type: &'static str,
        bytes: Bytes,
        guard: PermitGuard,
    ) -> Self {
        let stream = HeldBytesStream {
            bytes: Some(bytes),
            _guard: guard,
        };
        let mut response = Response::new(Body::from_stream(stream));
        *response.status_mut() = status;
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        Self { response }
    }
}

#[cfg(test)]
pub(super) fn prepared_response_for_test() -> PreparedUpstreamResponse {
    PreparedUpstreamResponse::from_bytes(
        StatusCode::OK,
        "application/json",
        Bytes::new(),
        PermitGuard::new(()),
    )
}

struct HeldBodyStream {
    first: Option<Bytes>,
    remaining: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    _guard: PermitGuard,
}

impl Stream for HeldBodyStream {
    type Item = Result<Bytes, reqwest::Error>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(first) = self.first.take() {
            return Poll::Ready(Some(Ok(first)));
        }
        self.remaining.as_mut().poll_next(context)
    }
}

struct HeldBytesStream {
    bytes: Option<Bytes>,
    _guard: PermitGuard,
}

impl Stream for HeldBytesStream {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.bytes.take().map(Ok))
    }
}

#[derive(Debug, Error)]
pub enum FabricTransportError {
    #[error("could not build gateway HTTP client")]
    HttpClient(#[source] reqwest::Error),
    #[error("could not build upstream request")]
    BuildRequest(#[source] reqwest::Error),
    #[error("upstream request failed before response headers")]
    Send(#[source] reqwest::Error),
    #[error("upstream response failed before the first body byte")]
    ReadFirstChunk(#[source] reqwest::Error),
    #[error("upstream response failed part-way through its body")]
    ReadBody(#[source] reqwest::Error),
    #[error("configured provider deadline elapsed before the first body byte")]
    ProviderTimeout,
    #[error("provider response exceeded its configured bound")]
    ProviderResponseTooLarge,
    #[error("provider returned an invalid response before commitment")]
    InvalidProviderResponse,
    #[error("Codex CLI failed before response commitment")]
    Codex(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("upstream answered with a redirect to an unconfigured host")]
    UnexpectedRedirect,
    #[error("configured first-byte deadline elapsed before the response committed")]
    FirstByteTimeout,
}

fn reject_redirect(response: &reqwest::Response) -> Result<(), FabricTransportError> {
    if response.status().is_redirection() {
        tracing::warn!(
            status = response.status().as_u16(),
            "upstream answered with a redirect; refusing to follow it"
        );
        return Err(FabricTransportError::UnexpectedRedirect);
    }
    Ok(())
}

pub(super) fn safe_response_headers(source: &HeaderMap) -> HeaderMap {
    const ALLOWED: [HeaderName; 14] = [
        CONTENT_TYPE,
        CACHE_CONTROL,
        RETRY_AFTER,
        HeaderName::from_static("x-generation-id"),
        HeaderName::from_static("openai-request-id"),
        HeaderName::from_static("x-ratelimit-limit"),
        HeaderName::from_static("x-ratelimit-remaining"),
        HeaderName::from_static("x-ratelimit-reset"),
        HeaderName::from_static("x-ratelimit-limit-requests"),
        HeaderName::from_static("x-ratelimit-limit-tokens"),
        HeaderName::from_static("x-ratelimit-remaining-requests"),
        HeaderName::from_static("x-ratelimit-remaining-tokens"),
        HeaderName::from_static("x-ratelimit-reset-requests"),
        HeaderName::from_static("x-ratelimit-reset-tokens"),
    ];
    let mut headers = HeaderMap::new();
    for name in ALLOWED {
        for value in source.get_all(&name) {
            headers.append(name.clone(), value.clone());
        }
    }
    headers
}
