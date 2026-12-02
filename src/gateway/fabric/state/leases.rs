//! Atomic lane-lease persistence, TTL refresh, and active-session counting.

use super::{NewUsageEvent, StateStore, StateStoreError};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

const LEASE_PRUNE_BATCH_SIZE: i64 = 1_000;

/// Whether a lease routes inference through Octoroute or tracks a native CLI lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseMode {
    Proxy,
    Native,
}

impl LeaseMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proxy => "proxy",
            Self::Native => "native",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "native" => Self::Native,
            _ => Self::Proxy,
        }
    }
}

/// Parameters for atomically reserving one lane lease.
#[derive(Debug, Clone)]
pub(crate) struct NewLeaseRequest {
    pub(crate) lease_id: String,
    pub(crate) client_name: String,
    pub(crate) route: String,
    pub(crate) mode: LeaseMode,
    pub(crate) target_kind: String,
    pub(crate) target_name: String,
    pub(crate) member_name: Option<String>,
    pub(crate) resource_group: Option<String>,
    pub(crate) model: String,
    pub(crate) model_revision: Option<String>,
    pub(crate) protocol: Option<String>,
    pub(crate) privacy: String,
    pub(crate) job_id: Option<String>,
    pub(crate) now_secs: i64,
    pub(crate) ttl_secs: i64,
    pub(crate) target_max_sessions: usize,
    pub(crate) member_max_sessions: Option<usize>,
    pub(crate) group_max_sessions: Option<usize>,
}

/// Persisted session/lane lease record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeaseRecord {
    pub(crate) lease_id: String,
    pub(crate) client_name: String,
    pub(crate) route: String,
    pub(crate) mode: LeaseMode,
    pub(crate) target_kind: String,
    pub(crate) target_name: String,
    pub(crate) member_name: Option<String>,
    pub(crate) resource_group: Option<String>,
    pub(crate) model: String,
    pub(crate) model_revision: Option<String>,
    pub(crate) protocol: Option<String>,
    pub(crate) privacy: String,
    pub(crate) job_id: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) last_activity_at: i64,
    pub(crate) expires_at: i64,
    pub(crate) released_at: Option<i64>,
    pub(crate) outcome: Option<String>,
}

impl LeaseRecord {
    pub(crate) fn target_key(&self) -> String {
        format!("{}:{}", self.target_kind, self.target_name)
    }

    pub(crate) fn is_active(&self, now_secs: i64) -> bool {
        self.released_at.is_none() && self.expires_at > now_secs
    }
}

/// Optional completion details submitted when releasing a lease.
#[derive(Debug, Clone, Default)]
pub(crate) struct LeaseReleaseReport {
    pub(crate) outcome: Option<String>,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_write_tokens: u64,
}

/// Atomic lease acquisition failures.
#[derive(Debug, Error)]
pub(crate) enum LeaseAcquireError {
    #[error("target lane capacity is full")]
    TargetBusy,
    #[error("member lane capacity is full")]
    MemberBusy,
    #[error("resource group lane capacity is full")]
    ResourceGroupBusy,
    #[error("lease identifier is already active")]
    DuplicateLease,
    #[error(transparent)]
    Store(#[from] StateStoreError),
}

/// Combined active lease counts by target and hardware resource group.
#[derive(Debug, Default)]
pub(crate) struct ActiveLeaseCounts {
    pub(crate) by_target: BTreeMap<String, usize>,
    pub(crate) by_group: BTreeMap<String, usize>,
}

/// Parameters for rebinding an existing lease after opt-in escalation or replica failover.
pub(crate) struct RebindLeaseTarget<'a> {
    pub(crate) lease_id: &'a str,
    pub(crate) target_kind: &'a str,
    pub(crate) target_name: &'a str,
    pub(crate) member_name: Option<&'a str>,
    pub(crate) resource_group: Option<&'a str>,
    pub(crate) model: &'a str,
    pub(crate) model_revision: Option<&'a str>,
    pub(crate) now_secs: i64,
}

impl StateStore {
    /// Atomically acquire one lane lease if target, optional member, and resource-group limits have capacity.
    pub(crate) fn try_acquire_lease(
        &self,
        req: &NewLeaseRequest,
    ) -> Result<LeaseRecord, LeaseAcquireError> {
        let mut conn = self.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StateStoreError::Sqlite)?;

        let duplicate: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM leases WHERE lease_id = ?1 AND released_at IS NULL AND expires_at > ?2",
                params![req.lease_id, req.now_secs],
                |row| row.get(0),
            )
            .map_err(StateStoreError::Sqlite)?;
        if duplicate > 0 {
            return Err(LeaseAcquireError::DuplicateLease);
        }

        let active_target: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM leases \
                 WHERE target_kind = ?1 AND target_name = ?2 \
                   AND released_at IS NULL AND expires_at > ?3",
                params![req.target_kind, req.target_name, req.now_secs],
                |row| row.get(0),
            )
            .map_err(StateStoreError::Sqlite)?;
        if usize::try_from(active_target).unwrap_or(usize::MAX) >= req.target_max_sessions {
            return Err(LeaseAcquireError::TargetBusy);
        }

        if let (Some(member), Some(member_limit)) =
            (req.member_name.as_deref(), req.member_max_sessions)
        {
            let active_member: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM leases \
                     WHERE target_kind = ?1 AND target_name = ?2 AND member_name = ?3 \
                       AND released_at IS NULL AND expires_at > ?4",
                    params![req.target_kind, req.target_name, member, req.now_secs],
                    |row| row.get(0),
                )
                .map_err(StateStoreError::Sqlite)?;
            if usize::try_from(active_member).unwrap_or(usize::MAX) >= member_limit {
                return Err(LeaseAcquireError::MemberBusy);
            }
        }

        if let (Some(group), Some(limit)) = (&req.resource_group, req.group_max_sessions) {
            let active_group: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM leases \
                     WHERE resource_group = ?1 \
                       AND released_at IS NULL AND expires_at > ?2",
                    params![group, req.now_secs],
                    |row| row.get(0),
                )
                .map_err(StateStoreError::Sqlite)?;
            if usize::try_from(active_group).unwrap_or(usize::MAX) >= limit {
                return Err(LeaseAcquireError::ResourceGroupBusy);
            }
        }

        let expires_at = req.now_secs.saturating_add(req.ttl_secs.max(1));
        tx.execute(
            "INSERT OR REPLACE INTO leases (
                lease_id, client_name, route, mode, target_kind, target_name,
                member_name, resource_group, model, model_revision, protocol,
                privacy, job_id, created_at, last_activity_at, expires_at,
                released_at, outcome
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14, ?14, ?15,
                NULL, NULL
            )",
            params![
                req.lease_id,
                req.client_name,
                req.route,
                req.mode.as_str(),
                req.target_kind,
                req.target_name,
                req.member_name,
                req.resource_group,
                req.model,
                req.model_revision,
                req.protocol,
                req.privacy,
                req.job_id,
                req.now_secs,
                expires_at,
            ],
        )
        .map_err(StateStoreError::Sqlite)?;
        tx.commit().map_err(StateStoreError::Sqlite)?;

        Ok(LeaseRecord {
            lease_id: req.lease_id.clone(),
            client_name: req.client_name.clone(),
            route: req.route.clone(),
            mode: req.mode,
            target_kind: req.target_kind.clone(),
            target_name: req.target_name.clone(),
            member_name: req.member_name.clone(),
            resource_group: req.resource_group.clone(),
            model: req.model.clone(),
            model_revision: req.model_revision.clone(),
            protocol: req.protocol.clone(),
            privacy: req.privacy.clone(),
            job_id: req.job_id.clone(),
            created_at: req.now_secs,
            last_activity_at: req.now_secs,
            expires_at,
            released_at: None,
            outcome: None,
        })
    }

    /// Look up one lease by ID (active or released).
    pub(crate) fn get_lease(&self, lease_id: &str) -> Result<Option<LeaseRecord>, StateStoreError> {
        let conn = self.lock();
        conn.query_row(
            "SELECT lease_id, client_name, route, mode, target_kind, target_name,
                    member_name, resource_group, model, model_revision, protocol,
                    privacy, job_id, created_at, last_activity_at, expires_at,
                    released_at, outcome
             FROM leases WHERE lease_id = ?1",
            params![lease_id],
            row_to_lease,
        )
        .optional()
        .map_err(StateStoreError::Sqlite)
    }

    /// List every currently active lease (`released_at IS NULL AND expires_at > now_secs`).
    pub(crate) fn list_active_leases(
        &self,
        now_secs: i64,
    ) -> Result<Vec<LeaseRecord>, StateStoreError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT lease_id, client_name, route, mode, target_kind, target_name,
                        member_name, resource_group, model, model_revision, protocol,
                        privacy, job_id, created_at, last_activity_at, expires_at,
                        released_at, outcome
                 FROM leases
                 WHERE released_at IS NULL AND expires_at > ?1
                 ORDER BY created_at ASC, lease_id ASC",
            )
            .map_err(StateStoreError::Sqlite)?;
        let rows = stmt
            .query_map(params![now_secs], row_to_lease)
            .map_err(StateStoreError::Sqlite)?;
        let mut leases = Vec::new();
        for row in rows {
            leases.push(row.map_err(StateStoreError::Sqlite)?);
        }
        Ok(leases)
    }

    /// Lightweight TTL touch for pinned data-plane turns (no follow-up `SELECT` or row allocation).
    pub(crate) fn touch_lease(
        &self,
        lease_id: &str,
        now_secs: i64,
        ttl_secs: i64,
    ) -> Result<bool, StateStoreError> {
        let expires_at = now_secs.saturating_add(ttl_secs.max(1));
        let conn = self.lock();
        let updated = conn
            .execute(
                "UPDATE leases
                 SET last_activity_at = ?2, expires_at = ?3
                 WHERE lease_id = ?1 AND released_at IS NULL AND expires_at > ?2",
                params![lease_id, now_secs, expires_at],
            )
            .map_err(StateStoreError::Sqlite)?;
        Ok(updated > 0)
    }

    /// Extend an active lease's TTL and return the updated record in a single round-trip.
    pub(crate) fn heartbeat_lease(
        &self,
        lease_id: &str,
        now_secs: i64,
        ttl_secs: i64,
    ) -> Result<Option<LeaseRecord>, StateStoreError> {
        let expires_at = now_secs.saturating_add(ttl_secs.max(1));
        let conn = self.lock();
        conn.query_row(
            "UPDATE leases
             SET last_activity_at = ?2, expires_at = ?3
             WHERE lease_id = ?1 AND released_at IS NULL AND expires_at > ?2
             RETURNING lease_id, client_name, route, mode, target_kind, target_name,
                       member_name, resource_group, model, model_revision, protocol,
                       privacy, job_id, created_at, last_activity_at, expires_at,
                       released_at, outcome",
            params![lease_id, now_secs, expires_at],
            row_to_lease,
        )
        .optional()
        .map_err(StateStoreError::Sqlite)
    }

    /// Update a pinned lease's target/member (used only when opt-in `pin_policy` permits failover).
    pub(crate) fn rebind_lease_target(
        &self,
        rebind: &RebindLeaseTarget<'_>,
    ) -> Result<bool, StateStoreError> {
        let conn = self.lock();
        let rows = conn
            .execute(
                "UPDATE leases
                 SET target_kind = ?2, target_name = ?3, member_name = ?4,
                     resource_group = ?5, model = ?6, model_revision = ?7,
                     last_activity_at = ?8
                 WHERE lease_id = ?1 AND released_at IS NULL AND expires_at > ?8",
                params![
                    rebind.lease_id,
                    rebind.target_kind,
                    rebind.target_name,
                    rebind.member_name,
                    rebind.resource_group,
                    rebind.model,
                    rebind.model_revision,
                    rebind.now_secs,
                ],
            )
            .map_err(StateStoreError::Sqlite)?;
        Ok(rows > 0)
    }

    /// Atomically release an active lease and record any reported usage at most once.
    ///
    /// Returns `(record, newly_released)` so callers never double-count reported
    /// usage or metrics on retried `DELETE /v1/leases/{id}` requests.
    pub(crate) fn release_lease(
        &self,
        lease_id: &str,
        now_secs: i64,
        report: Option<&LeaseReleaseReport>,
    ) -> Result<Option<(LeaseRecord, bool)>, StateStoreError> {
        let mut conn = self.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StateStoreError::Sqlite)?;
        let Some(mut lease) = tx
            .query_row(
                "SELECT lease_id, client_name, route, mode, target_kind, target_name,
                        member_name, resource_group, model, model_revision, protocol,
                        privacy, job_id, created_at, last_activity_at, expires_at,
                        released_at, outcome
                 FROM leases WHERE lease_id = ?1",
                params![lease_id],
                row_to_lease,
            )
            .optional()
            .map_err(StateStoreError::Sqlite)?
        else {
            return Ok(None);
        };

        let outcome = report.and_then(|r| r.outcome.as_deref());
        let newly_released = tx
            .execute(
                "UPDATE leases
                 SET released_at = ?2,
                     outcome = COALESCE(?3, outcome),
                     last_activity_at = ?2
                 WHERE lease_id = ?1 AND released_at IS NULL",
                params![lease_id, now_secs, outcome],
            )
            .map_err(StateStoreError::Sqlite)?
            > 0;

        if newly_released {
            lease.released_at = Some(now_secs);
            if let Some(outcome) = outcome {
                lease.outcome = Some(outcome.to_string());
            }
            lease.last_activity_at = now_secs;

            if let Some(report) = report
                && (report.input_tokens > 0
                    || report.output_tokens > 0
                    || report.cache_read_tokens > 0
                    || report.cache_write_tokens > 0)
            {
                let duration_ms = u64::try_from((now_secs - lease.created_at).max(0))
                    .unwrap_or(0)
                    .saturating_mul(1_000);
                super::usage::insert_usage_event(
                    &tx,
                    &NewUsageEvent {
                        ts: now_secs,
                        client_name: lease.client_name.clone(),
                        route: lease.route.clone(),
                        lease_id: Some(lease.lease_id.clone()),
                        job_id: lease.job_id.clone(),
                        target_kind: lease.target_kind.clone(),
                        target_name: lease.target_name.clone(),
                        member_name: lease.member_name.clone(),
                        model: lease.model.clone(),
                        protocol: lease
                            .protocol
                            .clone()
                            .unwrap_or_else(|| "external_managed".to_string()),
                        status_code: 200,
                        input_tokens: report.input_tokens,
                        output_tokens: report.output_tokens,
                        cache_read_tokens: report.cache_read_tokens,
                        cache_write_tokens: report.cache_write_tokens,
                        duration_ms,
                    },
                )?;
            }
        }

        tx.commit().map_err(StateStoreError::Sqlite)?;
        Ok(Some((lease, newly_released)))
    }

    /// Count active leases keyed by `"pool:<name>"` / `"provider:<name>"` using the partial open-lease index.
    pub(crate) fn active_lease_counts(
        &self,
        now_secs: i64,
    ) -> Result<BTreeMap<String, usize>, StateStoreError> {
        Ok(self.active_lease_summary(now_secs)?.by_target)
    }

    /// Count active leases per member for one local pool (`member_name -> count`) via `idx_leases_open_target`.
    pub(crate) fn active_pool_member_counts(
        &self,
        pool_name: &str,
        now_secs: i64,
    ) -> Result<BTreeMap<String, usize>, StateStoreError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT member_name, COUNT(*)
                 FROM leases
                 WHERE target_kind = 'pool' AND target_name = ?1
                   AND member_name IS NOT NULL
                   AND released_at IS NULL AND expires_at > ?2
                 GROUP BY member_name",
            )
            .map_err(StateStoreError::Sqlite)?;
        let rows = stmt
            .query_map(params![pool_name, now_secs], |row| {
                let member: String = row.get(0)?;
                let count: i64 = row.get(1)?;
                Ok((member, usize::try_from(count).unwrap_or(usize::MAX)))
            })
            .map_err(StateStoreError::Sqlite)?;
        let mut counts = BTreeMap::new();
        for row in rows {
            let (member, count) = row.map_err(StateStoreError::Sqlite)?;
            counts.insert(member, count);
        }
        Ok(counts)
    }

    /// Count active leases by target and hardware `resource_group` in one covering partial-index scan.
    pub(crate) fn active_lease_summary(
        &self,
        now_secs: i64,
    ) -> Result<ActiveLeaseCounts, StateStoreError> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT target_kind, target_name, resource_group
                 FROM leases
                 WHERE released_at IS NULL AND expires_at > ?1",
            )
            .map_err(StateStoreError::Sqlite)?;
        let rows = stmt
            .query_map(params![now_secs], |row| {
                let kind: String = row.get(0)?;
                let name: String = row.get(1)?;
                let group: Option<String> = row.get(2)?;
                Ok((kind, name, group))
            })
            .map_err(StateStoreError::Sqlite)?;
        let mut counts = ActiveLeaseCounts::default();
        for row in rows {
            let (kind, name, group) = row.map_err(StateStoreError::Sqlite)?;
            *counts
                .by_target
                .entry(format!("{kind}:{name}"))
                .or_insert(0) += 1;
            if let Some(group) = group {
                *counts.by_group.entry(group).or_insert(0) += 1;
            }
        }
        Ok(counts)
    }

    /// Delete released or expired leases older than `cutoff_secs` in bounded batches,
    /// releasing the SQLite lock between batches.
    pub fn prune_inactive_leases_older_than(
        &self,
        cutoff_secs: i64,
    ) -> Result<usize, StateStoreError> {
        let mut total_deleted = 0usize;
        loop {
            let deleted = {
                let conn = self.lock();
                conn.execute(
                    "DELETE FROM leases
                     WHERE lease_id IN (
                         SELECT lease_id FROM leases
                         WHERE (released_at IS NOT NULL AND released_at < ?1)
                            OR (released_at IS NULL AND expires_at < ?1)
                         LIMIT ?2
                     )",
                    params![cutoff_secs, LEASE_PRUNE_BATCH_SIZE],
                )
                .map_err(StateStoreError::Sqlite)?
            };
            total_deleted = total_deleted.saturating_add(deleted);
            if deleted < usize::try_from(LEASE_PRUNE_BATCH_SIZE).unwrap_or(1_000) {
                break;
            }
        }
        Ok(total_deleted)
    }
}

fn row_to_lease(row: &rusqlite::Row<'_>) -> rusqlite::Result<LeaseRecord> {
    let mode_raw: String = row.get(3)?;
    Ok(LeaseRecord {
        lease_id: row.get(0)?,
        client_name: row.get(1)?,
        route: row.get(2)?,
        mode: LeaseMode::parse(&mode_raw),
        target_kind: row.get(4)?,
        target_name: row.get(5)?,
        member_name: row.get(6)?,
        resource_group: row.get(7)?,
        model: row.get(8)?,
        model_revision: row.get(9)?,
        protocol: row.get(10)?,
        privacy: row.get(11)?,
        job_id: row.get(12)?,
        created_at: row.get(13)?,
        last_activity_at: row.get(14)?,
        expires_at: row.get(15)?,
        released_at: row.get(16)?,
        outcome: row.get(17)?,
    })
}
