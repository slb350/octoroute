//! Public and internal admission types for configured inference providers.

use crate::gateway::fabric::{
    ProviderProtocol, codex::CodexRequest, queue::PriorityPermit, transport::UpstreamDeadlines,
};
use axum::http::StatusCode;
use bytes::Bytes;
use reqwest::Url;
use secrecy::SecretString;

/// Whether an upstream or its authenticating proxy refused Octoroute's credential.
pub(in crate::gateway::fabric) const fn is_upstream_credential_rejection(
    status: StatusCode,
) -> bool {
    matches!(
        status,
        StatusCode::UNAUTHORIZED
            | StatusCode::FORBIDDEN
            | StatusCode::PROXY_AUTHENTICATION_REQUIRED
    )
}

/// Bounded provider state used by readiness, fallback policy, and error mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderAdmissionState {
    Ready,
    Disabled,
    Incompatible,
    Busy,
    Unavailable,
    /// Excluded from default fallback so an expired key never silently bills another provider.
    Unauthenticated,
    /// Provider hit a configured quota cap, fail-closed staleness, or drain override.
    BudgetExhausted,
    /// Provider is inside an active reactive 429 cooldown window.
    RateLimited,
}

/// Result of attempting to reserve one configured provider.
pub enum ProviderAdmissionOutcome {
    Admitted(Box<ProviderLease>),
    Rejected(ProviderAdmissionState),
}

/// One provider dispatch with its isolated credential/process state and permit.
pub struct ProviderLease {
    pub(super) provider: String,
    pub(super) model: String,
    pub(super) protocol_label: &'static str,
    pub(super) dispatch: ProviderDispatch,
    pub(super) deadlines: UpstreamDeadlines,
    pub(super) permit: PriorityPermit,
}

impl ProviderLease {
    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn protocol_label(&self) -> &'static str {
        self.protocol_label
    }

    pub(in crate::gateway::fabric) fn into_transport_parts(
        self,
    ) -> (ProviderDispatch, UpstreamDeadlines, PriorityPermit) {
        (self.dispatch, self.deadlines, self.permit)
    }
}

pub(in crate::gateway::fabric) enum ProviderDispatch {
    Http(HttpProviderDispatch),
    Codex(CodexRequest),
}

pub(in crate::gateway::fabric) struct HttpProviderDispatch {
    pub(in crate::gateway::fabric) url: Url,
    pub(in crate::gateway::fabric) model: String,
    pub(in crate::gateway::fabric) api_key: SecretString,
    pub(in crate::gateway::fabric) body: Bytes,
    pub(in crate::gateway::fabric) adapter: ProviderHttpAdapter,
    pub(in crate::gateway::fabric) headers: ProviderDispatchHeaders,
    pub(in crate::gateway::fabric) anthropic_beta: Option<String>,
}

pub(in crate::gateway::fabric) enum ProviderDispatchHeaders {
    Default,
    OpenRouterAuto,
    OpenCodeGo { session_id: String },
}

#[derive(Debug, Clone, Copy)]
pub(in crate::gateway::fabric) enum ProviderHttpAdapter {
    /// Opaque JSON/SSE passthrough (OpenAI Chat, OpenAI Responses, or Anthropic native `/v1/messages`).
    Passthrough(ProviderProtocol),
    /// OpenAI Chat Completions <-> Anthropic Messages translation.
    AnthropicTranslate { stream: bool },
}

impl ProviderHttpAdapter {
    pub(in crate::gateway::fabric) const fn protocol(self) -> ProviderProtocol {
        match self {
            Self::Passthrough(protocol) => protocol,
            Self::AnthropicTranslate { .. } => ProviderProtocol::Anthropic,
        }
    }
}
