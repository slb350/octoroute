//! One local pool member: pluggable health, slot/status, and token-count probing.

use super::{HEALTH_CACHE_TTL, PROBE_TIMEOUT, PoolAdmissionState};
use crate::gateway::fabric::{
    ContextAdmissionMode, LocalProbeMode,
    bounded_response::{self, BoundedResponseError},
    provider::is_upstream_credential_rejection,
    queue::{PriorityPermit, PrioritySemaphore, RoutePriority},
    resource_group::ResourceGroup,
};
use crate::gateway::{http_client::authorized, request::InboundProtocol};
use bytes::Bytes;
use reqwest::{Client, Response, StatusCode, Url};
use secrecy::SecretString;
use serde::{Deserialize, de::DeserializeOwned};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Ceiling on a probe response body (1 MiB covers large llama.cpp `/slots` replies).
const MAX_PROBE_BODY_BYTES: usize = 1_048_576;
/// Cache duration for 404/405 responses on optional `/v1/status` endpoints.
const STATUS_ABSENT_CACHE_TTL: Duration = Duration::from_secs(60);

fn is_status_absent_at(now: Instant, until: Option<Instant>) -> bool {
    until.is_some_and(|deadline| now < deadline)
}

async fn bounded_json<T: DeserializeOwned>(response: Response) -> Option<T> {
    let body = match bounded_response::read(response, MAX_PROBE_BODY_BYTES).await {
        Ok(body) => body,
        Err(BoundedResponseError::TooLarge) => {
            tracing::warn!(
                ceiling_bytes = MAX_PROBE_BODY_BYTES,
                "a local member probe response exceeded the bounded read ceiling and was discarded"
            );
            return None;
        }
        Err(BoundedResponseError::Read { .. }) => return None,
    };
    serde_json::from_slice(&body).ok()
}

pub(super) struct Member {
    pub(super) name: String,
    pub(super) priority: u16,
    pub(super) api_key: Option<SecretString>,
    pub(super) client: Client,
    pub(super) probe_mode: LocalProbeMode,
    pub(super) context_admission: ContextAdmissionMode,
    pub(super) health_url: Url,
    pub(super) status_url: Option<Url>,
    pub(super) slots_url: Url,
    pub(super) input_tokens_url: Url,
    pub(super) chat_url: Url,
    pub(super) messages_url: Url,
    pub(super) permits: PrioritySemaphore,
    pub(super) resource_group: Option<ResourceGroup>,
    #[cfg(test)]
    pub(super) max_in_flight: usize,
    pub(super) max_active_sessions: usize,
    pub(super) cached_health: Mutex<Option<CachedHealth>>,
    pub(super) status_absent_until: Mutex<Option<Instant>>,
    pub(super) token_count_timeout: Duration,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct CachedHealth {
    checked_at: Instant,
    state: MemberState,
}

impl CachedHealth {
    fn is_fresh_at(self, now: Instant) -> bool {
        now.saturating_duration_since(self.checked_at) < HEALTH_CACHE_TTL
    }
}

#[derive(Debug, Deserialize)]
struct HealthResponse {
    status: String,
}

#[derive(Debug, Deserialize)]
struct SlotResponse {
    is_processing: bool,
}

#[derive(Debug, Deserialize)]
struct GenericStatusResponse {
    #[serde(default)]
    busy: Option<bool>,
    #[serde(default)]
    queue_full: Option<bool>,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InputTokenResponse {
    input_tokens: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MemberState {
    Ready,
    Busy,
    Unhealthy,
    Unauthenticated,
}

/// Why a token count could not be obtained from a member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InputTokenError {
    Transport,
    Unsupported,
    Busy,
    Unauthenticated,
    RequestRejected,
}

/// Holds both the member turn permit and any shared hardware resource-group permit.
#[derive(Debug)]
pub(crate) struct MemberPermits {
    _member: PriorityPermit,
    _group: Option<PriorityPermit>,
}

impl Member {
    /// Acquire optional shared resource-group and member permits within one shared deadline.
    ///
    /// Acquiring the shared hardware group first avoids holding a member permit
    /// idle while waiting in a saturated GPU/memory queue.
    pub(super) async fn acquire_permits(
        &self,
        priority: RoutePriority,
        timeout: Duration,
    ) -> Option<MemberPermits> {
        let deadline = Instant::now().checked_add(timeout);
        let group_permit = match &self.resource_group {
            Some(group) => Some(group.acquire(priority, timeout).await.ok()?),
            None => None,
        };
        let remaining = if timeout.is_zero() {
            Duration::ZERO
        } else {
            deadline.map_or(timeout, |dl| dl.saturating_duration_since(Instant::now()))
        };
        let member_permit = self.permits.acquire(priority, remaining).await.ok()?;
        Some(MemberPermits {
            _member: member_permit,
            _group: group_permit,
        })
    }

    pub(super) fn immediately_available(&self) -> bool {
        self.permits.available() > 0
            && self
                .resource_group
                .as_ref()
                .is_none_or(|group| group.available() > 0)
    }

    pub(super) fn in_flight(&self) -> usize {
        self.permits.in_flight()
    }

    pub(super) fn has_loaded_model(&self, model: &str) -> bool {
        self.resource_group
            .as_ref()
            .is_some_and(|group| group.has_loaded_model(model))
    }

    pub(super) fn mark_loaded_model(&self, model: &str) {
        if let Some(group) = &self.resource_group {
            group.mark_loaded_model(model);
        }
    }

    #[cfg(test)]
    pub(super) async fn mark_ready_for_test(&self) {
        *self.cached_health.lock().await = Some(CachedHealth {
            checked_at: Instant::now(),
            state: MemberState::Ready,
        });
    }

    pub(super) async fn availability_state(&self) -> MemberState {
        if let Some(state) = self.fresh_cached_health().await {
            return match state {
                MemberState::Ready => self.capacity_probe().await,
                other => other,
            };
        }
        let (health, capacity) = tokio::join!(self.refresh_health(), self.capacity_probe());
        match health {
            MemberState::Ready => capacity,
            other => other,
        }
    }

    async fn fresh_cached_health(&self) -> Option<MemberState> {
        let cached = self.cached_health.lock().await;
        cached
            .filter(|value| value.is_fresh_at(Instant::now()))
            .map(|value| value.state)
    }

    async fn refresh_health(&self) -> MemberState {
        let mut cached = self.cached_health.lock().await;
        if let Some(value) = *cached
            && value.is_fresh_at(Instant::now())
        {
            return value.state;
        }
        let state = self.probe_health().await;
        *cached = Some(CachedHealth {
            checked_at: Instant::now(),
            state,
        });
        state
    }

    async fn probe_health(&self) -> MemberState {
        match authorized(
            self.client.get(self.health_url.clone()),
            self.api_key.as_ref(),
        )
        .timeout(PROBE_TIMEOUT)
        .send()
        .await
        {
            Ok(response) if response.status().is_success() => match self.probe_mode {
                LocalProbeMode::LlamaCpp => {
                    if bounded_json::<HealthResponse>(response)
                        .await
                        .is_some_and(|response| response.status == "ok")
                    {
                        MemberState::Ready
                    } else {
                        MemberState::Unhealthy
                    }
                }
                LocalProbeMode::Strata
                | LocalProbeMode::Omlx
                | LocalProbeMode::OpenAiCompatible => {
                    // Drain up to probe bound; non-llama.cpp servers may return empty 200 or JSON status.
                    let Ok(body) = bounded_response::read(response, MAX_PROBE_BODY_BYTES).await
                    else {
                        return MemberState::Unhealthy;
                    };
                    if let Ok(parsed) = serde_json::from_slice::<GenericStatusResponse>(&body) {
                        if parsed.busy == Some(true)
                            || parsed.queue_full == Some(true)
                            || parsed.status.as_deref() == Some("busy")
                        {
                            return MemberState::Busy;
                        }
                        if matches!(
                            parsed.status.as_deref(),
                            Some("error" | "unhealthy" | "loading")
                        ) {
                            return MemberState::Unhealthy;
                        }
                    }
                    MemberState::Ready
                }
            },
            Ok(response) if is_upstream_credential_rejection(response.status()) => {
                MemberState::Unauthenticated
            }
            Ok(response)
                if matches!(
                    response.status(),
                    StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
                ) && self.probe_mode != LocalProbeMode::LlamaCpp =>
            {
                MemberState::Busy
            }
            _ => MemberState::Unhealthy,
        }
    }

    async fn capacity_probe(&self) -> MemberState {
        match self.probe_mode {
            LocalProbeMode::LlamaCpp => self.slot_state().await,
            LocalProbeMode::Strata | LocalProbeMode::Omlx | LocalProbeMode::OpenAiCompatible => {
                let Some(status_url) = &self.status_url else {
                    return MemberState::Ready;
                };
                self.generic_status_state(status_url).await
            }
        }
    }

    async fn generic_status_state(&self, status_url: &Url) -> MemberState {
        if is_status_absent_at(Instant::now(), *self.status_absent_until.lock().await) {
            return MemberState::Ready;
        }
        let response = match authorized(self.client.get(status_url.clone()), self.api_key.as_ref())
            .timeout(PROBE_TIMEOUT)
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) => return MemberState::Unhealthy,
        };
        if matches!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
        ) {
            return MemberState::Busy;
        }
        if is_upstream_credential_rejection(response.status()) {
            return MemberState::Unauthenticated;
        }
        // Treat 404/405 on optional status endpoints gracefully and negatively cache for 60s.
        if matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ) {
            *self.status_absent_until.lock().await = Some(Instant::now() + STATUS_ABSENT_CACHE_TTL);
            return MemberState::Ready;
        }
        if !response.status().is_success() {
            return MemberState::Unhealthy;
        }
        let Ok(body) = bounded_response::read(response, MAX_PROBE_BODY_BYTES).await else {
            return MemberState::Unhealthy;
        };
        if let Ok(parsed) = serde_json::from_slice::<GenericStatusResponse>(&body)
            && (parsed.busy == Some(true)
                || parsed.queue_full == Some(true)
                || parsed.status.as_deref() == Some("busy"))
        {
            return MemberState::Busy;
        }
        MemberState::Ready
    }

    async fn slot_state(&self) -> MemberState {
        let response = match authorized(
            self.client.get(self.slots_url.clone()),
            self.api_key.as_ref(),
        )
        .timeout(PROBE_TIMEOUT)
        .send()
        .await
        {
            Ok(response) => response,
            Err(_) => return MemberState::Unhealthy,
        };
        if response.status() == StatusCode::SERVICE_UNAVAILABLE {
            return MemberState::Busy;
        }
        if is_upstream_credential_rejection(response.status()) {
            return MemberState::Unauthenticated;
        }
        if !response.status().is_success() {
            return MemberState::Unhealthy;
        }
        match bounded_json::<Vec<SlotResponse>>(response).await {
            Some(slots) if slots.iter().any(|slot| !slot.is_processing) => MemberState::Ready,
            Some(slots) if !slots.is_empty() => MemberState::Busy,
            _ => MemberState::Unhealthy,
        }
    }

    pub(super) async fn input_tokens(
        &self,
        body: Bytes,
        protocol: InboundProtocol,
    ) -> Result<u32, InputTokenError> {
        match self.context_admission {
            ContextAdmissionMode::Skip => Ok(0),
            ContextAdmissionMode::Estimate => Ok(estimate_input_tokens(&body)),
            ContextAdmissionMode::Exact => {
                if protocol == InboundProtocol::AnthropicMessages {
                    Ok(estimate_input_tokens(&body))
                } else {
                    self.exact_input_tokens(body).await
                }
            }
        }
    }

    async fn exact_input_tokens(&self, body: Bytes) -> Result<u32, InputTokenError> {
        let response = authorized(
            self.client.post(self.input_tokens_url.clone()),
            self.api_key.as_ref(),
        )
        .timeout(self.token_count_timeout)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| InputTokenError::Transport)?;
        let status = response.status();
        if !status.is_success() {
            tracing::warn!(
                member = self.name.as_str(),
                status = status.as_u16(),
                "llama.cpp token-count endpoint answered with a non-success status"
            );
            return Err(classify_token_count_status(status));
        }
        bounded_json::<InputTokenResponse>(response)
            .await
            .map(|response| response.input_tokens)
            .ok_or(InputTokenError::Unsupported)
    }

    pub(super) async fn token_count_readiness(&self, probe_body: Bytes) -> PoolAdmissionState {
        if self.context_admission != ContextAdmissionMode::Exact {
            return PoolAdmissionState::Ready;
        }
        match self.exact_input_tokens(probe_body).await {
            Ok(_) => PoolAdmissionState::Ready,
            Err(InputTokenError::Transport) => PoolAdmissionState::Unhealthy,
            Err(InputTokenError::Busy) => PoolAdmissionState::Busy,
            Err(InputTokenError::Unauthenticated) => PoolAdmissionState::Unauthenticated,
            Err(InputTokenError::Unsupported | InputTokenError::RequestRejected) => {
                PoolAdmissionState::TokenCountUnavailable
            }
        }
    }
}

fn estimate_input_tokens(body: &[u8]) -> u32 {
    // Conservative ~3 bytes/token estimate bounds context without needing llama.cpp `/input_tokens`.
    u32::try_from(body.len().div_ceil(3)).unwrap_or(u32::MAX)
}

fn classify_token_count_status(status: StatusCode) -> InputTokenError {
    match status {
        StatusCode::UNAUTHORIZED
        | StatusCode::FORBIDDEN
        | StatusCode::PROXY_AUTHENTICATION_REQUIRED => InputTokenError::Unauthenticated,
        StatusCode::TOO_MANY_REQUESTS => InputTokenError::Busy,
        StatusCode::REQUEST_TIMEOUT => InputTokenError::Transport,
        StatusCode::NOT_FOUND => InputTokenError::Unsupported,
        status if status.is_client_error() => InputTokenError::RequestRejected,
        _ => InputTokenError::Unsupported,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CachedHealth, HEALTH_CACHE_TTL, HealthResponse, MAX_PROBE_BODY_BYTES, Member,
        STATUS_ABSENT_CACHE_TTL, bounded_json, is_status_absent_at,
    };
    use crate::gateway::fabric::{ContextAdmissionMode, LocalProbeMode, queue::PrioritySemaphore};
    use reqwest::{Client, Url};
    use std::time::{Duration, Instant};
    use tokio::sync::Mutex;

    #[test]
    fn cached_health_expires_exactly_at_its_ttl() {
        let checked_at = Instant::now();
        let cached = CachedHealth {
            checked_at,
            state: super::MemberState::Ready,
        };

        assert!(cached.is_fresh_at(checked_at));
        assert!(cached.is_fresh_at(checked_at + HEALTH_CACHE_TTL - Duration::from_nanos(1)));
        assert!(!cached.is_fresh_at(checked_at + HEALTH_CACHE_TTL));
        assert!(!cached.is_fresh_at(checked_at + HEALTH_CACHE_TTL + Duration::from_nanos(1)));
    }

    #[tokio::test]
    async fn fresh_cached_health_returns_the_cached_verdict() {
        let url = Url::parse("http://127.0.0.1/").expect("URL");
        let member = Member {
            name: "worker-0".to_string(),
            priority: 1,
            api_key: None,
            client: Client::new(),
            probe_mode: LocalProbeMode::LlamaCpp,
            context_admission: ContextAdmissionMode::Exact,
            health_url: url.clone(),
            status_url: None,
            slots_url: url.clone(),
            input_tokens_url: url.clone(),
            chat_url: url.clone(),
            messages_url: url,
            permits: PrioritySemaphore::new(1, 0),
            resource_group: None,
            max_in_flight: 1,
            max_active_sessions: 1,
            cached_health: Mutex::new(Some(CachedHealth {
                checked_at: Instant::now(),
                state: super::MemberState::Unhealthy,
            })),
            status_absent_until: Mutex::new(None),
            token_count_timeout: Duration::from_secs(1),
        };

        assert_eq!(
            member.fresh_cached_health().await,
            Some(super::MemberState::Unhealthy)
        );
    }

    fn health_response(bytes: usize) -> reqwest::Response {
        let padding = bytes - r#"{"status":"ok","pad":""}"#.len();
        let body = format!(r#"{{"status":"ok","pad":"{}"}}"#, "x".repeat(padding));
        assert_eq!(body.len(), bytes);
        reqwest::Response::from(axum::http::Response::new(reqwest::Body::from(body)))
    }

    #[tokio::test]
    async fn a_probe_body_of_exactly_the_ceiling_is_accepted() {
        let health: Option<HealthResponse> =
            bounded_json(health_response(MAX_PROBE_BODY_BYTES)).await;
        assert_eq!(health.map(|health| health.status).as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn a_probe_body_one_byte_past_the_ceiling_is_refused() {
        let response = health_response(MAX_PROBE_BODY_BYTES + 1);
        assert!(bounded_json::<HealthResponse>(response).await.is_none());
    }

    #[test]
    fn status_absent_cache_expires_exactly_at_deadline() {
        let now = Instant::now();
        let deadline = now + STATUS_ABSENT_CACHE_TTL;
        assert!(!is_status_absent_at(now, None));
        assert!(is_status_absent_at(
            deadline - Duration::from_nanos(1),
            Some(deadline)
        ));
        assert!(!is_status_absent_at(deadline, Some(deadline)));
        assert!(!is_status_absent_at(
            deadline + Duration::from_nanos(1),
            Some(deadline)
        ));
    }
}
