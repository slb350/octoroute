//! Control-plane lane lease lifecycle (`POST/GET/DELETE /v1/leases*`) and shared control errors.

mod acquire;

pub use super::budget::SetOverridePayload;
pub use acquire::AcquireLeasePayload;

use super::{FabricGatewayService, FabricUpstreamTransport};
use crate::gateway::fabric::{
    state::{LeaseMode, LeaseRecord, LeaseReleaseReport, UsageAggregate},
    time_util::{format_rfc3339_utc, now_epoch_secs},
};
use serde::{Deserialize, Serialize};

/// Requested inbound proxy wire protocol for `POST /v1/leases`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseProtocol {
    ChatCompletions,
    AnthropicMessages,
    OpenAiResponses,
}

impl LeaseProtocol {
    /// Canonical snake_case wire label recorded on acquired proxy leases.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::AnthropicMessages => "anthropic_messages",
            Self::OpenAiResponses => "open_ai_responses",
        }
    }
}

/// Optional request body for `POST /v1/leases/{id}/heartbeat`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatLeasePayload {
    #[serde(default)]
    pub ttl_s: Option<u64>,
}

/// Optional request body for `DELETE /v1/leases/{id}` (especially for `external_managed` lanes).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseLeasePayload {
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub usage: Option<ReportedLeaseUsage>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportedLeaseUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

/// Public JSON view of a lane lease.
#[derive(Debug, Serialize)]
pub struct LeaseView {
    pub lease_id: String,
    pub client: String,
    pub route: String,
    pub mode: LeaseMode,
    pub target: String,
    pub member: Option<String>,
    pub resource_group: Option<String>,
    pub model: String,
    pub model_revision: Option<String>,
    pub protocol: Option<String>,
    pub privacy: String,
    pub job_id: Option<String>,
    pub created_at: String,
    pub last_activity_at: String,
    pub expires_at: String,
    pub released_at: Option<String>,
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageAggregate>,
}

impl LeaseView {
    pub(crate) fn from_record(record: LeaseRecord, usage: Option<UsageAggregate>) -> Self {
        let target = record.target_key();
        Self {
            lease_id: record.lease_id,
            client: record.client_name,
            route: record.route,
            mode: record.mode,
            target,
            member: record.member_name,
            resource_group: record.resource_group,
            model: record.model,
            model_revision: record.model_revision,
            protocol: record.protocol,
            privacy: record.privacy,
            job_id: record.job_id,
            created_at: format_rfc3339_utc(record.created_at),
            last_activity_at: format_rfc3339_utc(record.last_activity_at),
            expires_at: format_rfc3339_utc(record.expires_at),
            released_at: record.released_at.map(format_rfc3339_utc),
            outcome: record.outcome,
            usage,
        }
    }
}

/// Control-plane failure mapped cleanly to HTTP statuses.
#[derive(Debug)]
pub(crate) struct ControlError {
    pub(crate) status: axum::http::StatusCode,
    pub(crate) error_type: &'static str,
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) reset_at: Option<i64>,
}

impl ControlError {
    pub(super) fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::BAD_REQUEST,
            error_type: "invalid_request_error",
            code,
            message: message.into(),
            reset_at: None,
        }
    }

    pub(super) fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::NOT_FOUND,
            error_type: "invalid_request_error",
            code,
            message: message.into(),
            reset_at: None,
        }
    }

    pub(crate) fn store_error(message: impl Into<String>) -> Self {
        Self {
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            error_type: "upstream_error",
            code: "state_store_error",
            message: message.into(),
            reset_at: None,
        }
    }
}

impl<T> FabricGatewayService<T>
where
    T: FabricUpstreamTransport,
{
    pub(crate) fn list_leases(&self) -> Result<Vec<LeaseView>, ControlError> {
        let now = now_epoch_secs();
        let records = self
            .store
            .list_active_leases(now)
            .map_err(|_| ControlError::store_error("could not read active leases"))?;
        Ok(records
            .into_iter()
            .map(|r| LeaseView::from_record(r, None))
            .collect())
    }

    pub(crate) fn get_lease(&self, lease_id: &str) -> Result<LeaseView, ControlError> {
        let record = self
            .store
            .get_lease(lease_id)
            .map_err(|_| ControlError::store_error("could not look up lease"))?
            .ok_or_else(|| ControlError::not_found("lease_not_found", "unknown lease_id"))?;
        let usage = self.store.lease_usage(&record.lease_id).ok();
        Ok(LeaseView::from_record(record, usage))
    }

    pub(crate) fn heartbeat_lease(
        &self,
        lease_id: &str,
        payload: HeartbeatLeasePayload,
    ) -> Result<LeaseView, ControlError> {
        let runtime = self.runtime();
        let ttl_secs = match payload.ttl_s {
            Some(ttl) if (10..=86_400).contains(&ttl) => i64::try_from(ttl).unwrap_or(1_800),
            Some(_) => {
                return Err(ControlError::bad_request(
                    "invalid_ttl",
                    "ttl_s must be between 10 and 86400 seconds",
                ));
            }
            None => i64::try_from(runtime.config.server.default_lease_ttl_s).unwrap_or(1_800),
        };
        let record = self
            .store
            .heartbeat_lease(lease_id, now_epoch_secs(), ttl_secs)
            .map_err(|_| ControlError::store_error("could not heartbeat lease"))?
            .ok_or_else(|| {
                ControlError::not_found("lease_not_active", "lease not found or already expired")
            })?;
        Ok(LeaseView::from_record(record, None))
    }

    pub(crate) fn release_lease(
        &self,
        lease_id: &str,
        payload: ReleaseLeasePayload,
    ) -> Result<LeaseView, ControlError> {
        if let Some(outcome) = payload.outcome.as_deref()
            && (outcome.trim().is_empty()
                || outcome.len() > 128
                || outcome.chars().any(char::is_control))
        {
            return Err(ControlError::bad_request(
                "invalid_outcome",
                "outcome must be 1..=128 printable characters",
            ));
        }
        let runtime = self.runtime();
        let report = LeaseReleaseReport {
            outcome: payload.outcome,
            input_tokens: payload.usage.as_ref().map_or(0, |u| u.input_tokens),
            output_tokens: payload.usage.as_ref().map_or(0, |u| u.output_tokens),
            cache_read_tokens: payload.usage.as_ref().map_or(0, |u| u.cache_read_tokens),
            cache_write_tokens: payload.usage.as_ref().map_or(0, |u| u.cache_write_tokens),
        };
        let (record, newly_released) = self
            .store
            .release_lease(lease_id, now_epoch_secs(), Some(&report))
            .map_err(|_| ControlError::store_error("could not release lease"))?
            .ok_or_else(|| ControlError::not_found("lease_not_found", "unknown lease_id"))?;
        if newly_released {
            runtime.metrics.record_tokens(
                &record.target_key(),
                report.input_tokens,
                report.output_tokens,
                report.cache_read_tokens,
                report.cache_write_tokens,
            );
        }
        let usage = self.store.lease_usage(&record.lease_id).ok();
        Ok(LeaseView::from_record(record, usage))
    }
}
