//! Public admission outcomes, leases, options, and build errors for local inference pools.

use super::member::MemberPermits;
use crate::gateway::{
    fabric::{queue::RoutePriority, transport::UpstreamDeadlines},
    request::InboundProtocol,
};
use bytes::Bytes;
use reqwest::{Client, Url};
use secrecy::SecretString;
use std::{collections::BTreeMap, time::Duration};
use thiserror::Error;

/// Fail-closed result of trying to admit one request to a local pool.
#[derive(Debug)]
pub enum PoolAdmissionOutcome {
    Admitted(Box<PoolLease>),
    Rejected(PoolAdmissionState),
}

impl PoolAdmissionOutcome {
    pub fn state(&self) -> PoolAdmissionState {
        match self {
            Self::Admitted(_) => PoolAdmissionState::Ready,
            Self::Rejected(state) => *state,
        }
    }

    pub fn into_lease(self) -> Option<PoolLease> {
        match self {
            Self::Admitted(lease) => Some(*lease),
            Self::Rejected(_) => None,
        }
    }
}

/// Bounded local-pool admission state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolAdmissionState {
    Ready,
    Disabled,
    Incompatible,
    Busy,
    Unhealthy,
    ContextOverflow,
    TokenCountUnavailable,
    Unauthenticated,
}

/// Optional options controlling priority queueing and pinned-member selection.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LocalAdmitOptions<'a> {
    pub(crate) priority: RoutePriority,
    pub(crate) queue_timeout_override: Option<Duration>,
    pub(crate) pinned_member: Option<&'a str>,
    pub(crate) allow_replica_failover: bool,
    pub(crate) active_member_sessions: Option<&'a BTreeMap<String, usize>>,
    pub(crate) anthropic_beta: Option<&'a str>,
}

/// Lease held through the complete upstream response body.
pub struct PoolLease {
    pub(super) pool: String,
    pub(super) member: String,
    pub(super) resource_group: Option<String>,
    pub(super) model: String,
    pub(super) model_revision: String,
    pub(super) client: Client,
    pub(super) chat_url: Url,
    pub(super) api_key: Option<SecretString>,
    pub(super) request_body: Bytes,
    pub(super) protocol: InboundProtocol,
    pub(super) anthropic_beta: Option<String>,
    pub(super) member_max_active_sessions: usize,
    pub(super) deadlines: UpstreamDeadlines,
    pub(super) permits: MemberPermits,
}

impl std::fmt::Debug for PoolLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PoolLease")
            .field("pool", &self.pool)
            .field("member", &self.member)
            .field("resource_group", &self.resource_group)
            .field("model", &self.model)
            .field("model_revision", &self.model_revision)
            .field("request_body", &"[REDACTED]")
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

impl PoolLease {
    pub fn pool(&self) -> &str {
        &self.pool
    }

    pub fn member(&self) -> &str {
        &self.member
    }

    pub fn resource_group(&self) -> Option<&str> {
        self.resource_group.as_deref()
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn model_revision(&self) -> &str {
        &self.model_revision
    }

    pub fn chat_url(&self) -> &Url {
        &self.chat_url
    }

    pub fn member_max_active_sessions(&self) -> usize {
        self.member_max_active_sessions
    }

    pub(crate) fn into_transport_parts(
        self,
    ) -> (
        Client,
        Url,
        Option<SecretString>,
        Bytes,
        InboundProtocol,
        Option<String>,
        UpstreamDeadlines,
        MemberPermits,
    ) {
        (
            self.client,
            self.chat_url,
            self.api_key,
            self.request_body,
            self.protocol,
            self.anthropic_beta,
            self.deadlines,
            self.permits,
        )
    }
}

/// Build failures detected before the service starts accepting requests.
#[derive(Debug, Error)]
pub enum LlamaCppPoolBuildError {
    #[error("local pool `{pool}` has no enabled members")]
    NoEnabledMembers { pool: String },
    #[error(
        "environment variable `{name}` required by local member `{member}` is missing or empty"
    )]
    MissingEnvironmentVariable { member: String, name: String },
    #[error(
        "credential referenced by local member `{member}` must use visible ASCII without whitespace"
    )]
    InvalidCredential { member: String },
    #[error("could not resolve `{path}` for local member `{member}`")]
    InvalidPath { member: String, path: String },
    #[error("could not build isolated local HTTP client")]
    HttpClient(#[source] reqwest::Error),
}
