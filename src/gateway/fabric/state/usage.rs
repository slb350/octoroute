//! Passive and reported token usage ledger (strictly metadata, never prompt text)
//! with linearizable batched writes, indexed queries, and chunked retention pruning.

use super::{StateStore, StateStoreError};
use rusqlite::{
    Connection, TransactionBehavior, params, params_from_iter, types::Value as SqlValue,
};
use serde::Serialize;
use std::sync::{Mutex, atomic::Ordering};

const MAX_PENDING_USAGE_EVENTS: usize = 512;
const PRUNE_BATCH_SIZE: i64 = 1_000;

/// One completed inference turn or native-lane summary to append to SQLite.
#[derive(Debug, Clone)]
pub(crate) struct NewUsageEvent {
    pub(crate) ts: i64,
    pub(crate) client_name: String,
    pub(crate) route: String,
    pub(crate) lease_id: Option<String>,
    pub(crate) job_id: Option<String>,
    pub(crate) target_kind: String,
    pub(crate) target_name: String,
    pub(crate) member_name: Option<String>,
    pub(crate) model: String,
    pub(crate) protocol: String,
    pub(crate) status_code: u16,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_write_tokens: u64,
    pub(crate) duration_ms: u64,
}

/// Optional filter predicates for `GET /v1/usage`.
#[derive(Debug, Clone, Default)]
pub(crate) struct UsageFilter {
    pub(crate) client: Option<String>,
    pub(crate) route: Option<String>,
    pub(crate) job_id: Option<String>,
    pub(crate) lease_id: Option<String>,
    pub(crate) target: Option<String>,
    pub(crate) since: Option<i64>,
    pub(crate) until: Option<i64>,
}

/// Aggregated token & turn counters for one grouping key or overall query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct UsageAggregate {
    pub(crate) requests: u64,
    pub(crate) error_requests: u64,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_write_tokens: u64,
    pub(crate) total_duration_ms: u64,
}

/// Breakdown row grouped by `(client_name, target, model)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct UsageBreakdownRow {
    pub(crate) client: String,
    pub(crate) target: String,
    pub(crate) model: String,
    #[serde(flatten)]
    pub(crate) totals: UsageAggregate,
}

/// Full response payload for `GET /v1/usage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct UsageSummary {
    pub(crate) totals: UsageAggregate,
    pub(crate) breakdown: Vec<UsageBreakdownRow>,
}

impl StateStore {
    /// Non-blocking enqueue for passive stream-tapped usage events.
    ///
    /// Flushes on a background `spawn_blocking` worker in a single transaction,
    /// while `query_usage`/`lease_usage`/`prune_usage_older_than`/`Drop` flush
    /// under `conn` lock first to guarantee strict read-your-writes linearizability.
    pub(crate) fn enqueue_usage(&self, event: NewUsageEvent) {
        let pending_len = {
            let mut queue = self
                .inner
                .usage_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue.push(event);
            queue.len()
        };

        if pending_len >= MAX_PENDING_USAGE_EVENTS {
            if let Err(error) = self.flush_pending_usage() {
                tracing::warn!(%error, "could not flush batched usage events to SQLite");
            }
            return;
        }

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            if let Err(error) = self.flush_pending_usage() {
                tracing::warn!(%error, "could not persist usage event to SQLite");
            }
            return;
        };

        if self
            .inner
            .flusher_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let store = self.clone();
            handle.spawn_blocking(move || store.flush_background_batches());
        }
    }

    fn flush_background_batches(&self) {
        loop {
            if let Err(error) = self.flush_pending_usage() {
                tracing::warn!(%error, "could not flush background usage batch to SQLite");
            }
            self.inner.flusher_scheduled.store(false, Ordering::Release);
            let more = !self
                .inner
                .usage_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty();
            if more
                && self
                    .inner
                    .flusher_scheduled
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                continue;
            }
            break;
        }
    }

    fn flush_pending_usage(&self) -> Result<(), StateStoreError> {
        let mut conn = self.lock();
        flush_usage_queue_locked(&mut conn, &self.inner.usage_queue)
    }

    /// Query aggregated usage matching `filter`, dynamically omitting unset predicates so SQLite uses indexes.
    pub(crate) fn query_usage(
        &self,
        filter: &UsageFilter,
    ) -> Result<UsageSummary, StateStoreError> {
        let (target_kind, target_name) = match filter.target.as_deref() {
            Some(raw) => match raw.split_once(':') {
                Some((kind, name)) => (Some(kind.to_string()), Some(name.to_string())),
                None => (None, Some(raw.to_string())),
            },
            None => (None, None),
        };

        let mut sql = String::from(
            "SELECT client_name, target_kind, target_name, model,
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN status_code >= 400 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(input_tokens), 0),
                    COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_read_tokens), 0),
                    COALESCE(SUM(cache_write_tokens), 0),
                    COALESCE(SUM(duration_ms), 0)
             FROM usage_events",
        );
        let mut clauses: Vec<String> = Vec::with_capacity(8);
        let mut bound: Vec<SqlValue> = Vec::with_capacity(8);

        let mut push_eq = |col: &str, value: SqlValue| {
            bound.push(value);
            clauses.push(format!("{col} = ?{}", bound.len()));
        };
        if let Some(client) = &filter.client {
            push_eq("client_name", SqlValue::Text(client.clone()));
        }
        if let Some(route) = &filter.route {
            push_eq("route", SqlValue::Text(route.clone()));
        }
        if let Some(job_id) = &filter.job_id {
            push_eq("job_id", SqlValue::Text(job_id.clone()));
        }
        if let Some(lease_id) = &filter.lease_id {
            push_eq("lease_id", SqlValue::Text(lease_id.clone()));
        }
        if let Some(kind) = target_kind {
            push_eq("target_kind", SqlValue::Text(kind));
        }
        if let Some(name) = target_name {
            push_eq("target_name", SqlValue::Text(name));
        }
        if let Some(since) = filter.since {
            bound.push(SqlValue::Integer(since));
            clauses.push(format!("ts >= ?{}", bound.len()));
        }
        if let Some(until) = filter.until {
            bound.push(SqlValue::Integer(until));
            clauses.push(format!("ts <= ?{}", bound.len()));
        }
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(
            " GROUP BY client_name, target_kind, target_name, model
              ORDER BY client_name ASC, target_kind ASC, target_name ASC, model ASC",
        );

        let mut conn = self.lock();
        flush_usage_queue_locked(&mut conn, &self.inner.usage_queue)?;

        let mut stmt = conn.prepare(&sql).map_err(StateStoreError::Sqlite)?;
        let rows = stmt
            .query_map(params_from_iter(bound), |row| {
                let client: String = row.get(0)?;
                let kind: String = row.get(1)?;
                let name: String = row.get(2)?;
                let model: String = row.get(3)?;
                let totals = UsageAggregate {
                    requests: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                    error_requests: u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                    input_tokens: u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
                    output_tokens: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
                    cache_read_tokens: u64::try_from(row.get::<_, i64>(8)?).unwrap_or(0),
                    cache_write_tokens: u64::try_from(row.get::<_, i64>(9)?).unwrap_or(0),
                    total_duration_ms: u64::try_from(row.get::<_, i64>(10)?).unwrap_or(0),
                };
                Ok(UsageBreakdownRow {
                    client,
                    target: format!("{kind}:{name}"),
                    model,
                    totals,
                })
            })
            .map_err(StateStoreError::Sqlite)?;

        let mut breakdown = Vec::new();
        let mut totals = UsageAggregate::default();
        for row in rows {
            let entry = row.map_err(StateStoreError::Sqlite)?;
            totals.requests = totals.requests.saturating_add(entry.totals.requests);
            totals.error_requests = totals
                .error_requests
                .saturating_add(entry.totals.error_requests);
            totals.input_tokens = totals
                .input_tokens
                .saturating_add(entry.totals.input_tokens);
            totals.output_tokens = totals
                .output_tokens
                .saturating_add(entry.totals.output_tokens);
            totals.cache_read_tokens = totals
                .cache_read_tokens
                .saturating_add(entry.totals.cache_read_tokens);
            totals.cache_write_tokens = totals
                .cache_write_tokens
                .saturating_add(entry.totals.cache_write_tokens);
            totals.total_duration_ms = totals
                .total_duration_ms
                .saturating_add(entry.totals.total_duration_ms);
            breakdown.push(entry);
        }
        Ok(UsageSummary { totals, breakdown })
    }

    /// Direct indexed aggregate for one lease (`idx_usage_events_lease`, zero `GROUP BY` or temp B-tree).
    pub(crate) fn lease_usage(&self, lease_id: &str) -> Result<UsageAggregate, StateStoreError> {
        let mut conn = self.lock();
        flush_usage_queue_locked(&mut conn, &self.inner.usage_queue)?;
        conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN status_code >= 400 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(input_tokens), 0),
                    COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_read_tokens), 0),
                    COALESCE(SUM(cache_write_tokens), 0),
                    COALESCE(SUM(duration_ms), 0)
             FROM usage_events
             WHERE lease_id = ?1",
            params![lease_id],
            |row| {
                Ok(UsageAggregate {
                    requests: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                    error_requests: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                    input_tokens: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                    output_tokens: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                    cache_read_tokens: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                    cache_write_tokens: u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                    total_duration_ms: u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
                })
            },
        )
        .map_err(StateStoreError::Sqlite)
    }

    /// Delete usage rows older than `cutoff_secs` in bounded batches, releasing the SQLite lock between batches.
    pub(crate) fn prune_usage_older_than(
        &self,
        cutoff_secs: i64,
    ) -> Result<usize, StateStoreError> {
        self.flush_pending_usage()?;
        let mut total_deleted = 0usize;
        loop {
            let deleted = {
                let conn = self.lock();
                conn.execute(
                    "DELETE FROM usage_events
                     WHERE id IN (SELECT id FROM usage_events WHERE ts < ?1 LIMIT ?2)",
                    params![cutoff_secs, PRUNE_BATCH_SIZE],
                )
                .map_err(StateStoreError::Sqlite)?
            };
            total_deleted = total_deleted.saturating_add(deleted);
            if deleted < usize::try_from(PRUNE_BATCH_SIZE).unwrap_or(1_000) {
                break;
            }
        }
        Ok(total_deleted)
    }
}

pub(super) fn flush_usage_queue_locked(
    conn: &mut Connection,
    queue: &Mutex<Vec<NewUsageEvent>>,
) -> Result<(), StateStoreError> {
    let batch = {
        let mut guard = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_empty() {
            return Ok(());
        }
        std::mem::take(&mut *guard)
    };
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StateStoreError::Sqlite)?;
    {
        let mut stmt = tx
            .prepare(INSERT_USAGE_SQL)
            .map_err(StateStoreError::Sqlite)?;
        for event in &batch {
            execute_insert_stmt(&mut stmt, event)?;
        }
    }
    tx.commit().map_err(StateStoreError::Sqlite)?;
    Ok(())
}

const INSERT_USAGE_SQL: &str = "INSERT INTO usage_events (
    ts, client_name, route, lease_id, job_id,
    target_kind, target_name, member_name, model, protocol,
    status_code, input_tokens, output_tokens,
    cache_read_tokens, cache_write_tokens, duration_ms
) VALUES (
    ?1, ?2, ?3, ?4, ?5,
    ?6, ?7, ?8, ?9, ?10,
    ?11, ?12, ?13,
    ?14, ?15, ?16
)";

fn execute_insert_stmt(
    stmt: &mut rusqlite::Statement<'_>,
    event: &NewUsageEvent,
) -> Result<(), StateStoreError> {
    stmt.execute(params![
        event.ts,
        event.client_name,
        event.route,
        event.lease_id,
        event.job_id,
        event.target_kind,
        event.target_name,
        event.member_name,
        event.model,
        event.protocol,
        i64::from(event.status_code),
        i64::try_from(event.input_tokens).unwrap_or(i64::MAX),
        i64::try_from(event.output_tokens).unwrap_or(i64::MAX),
        i64::try_from(event.cache_read_tokens).unwrap_or(i64::MAX),
        i64::try_from(event.cache_write_tokens).unwrap_or(i64::MAX),
        i64::try_from(event.duration_ms).unwrap_or(i64::MAX),
    ])
    .map_err(StateStoreError::Sqlite)?;
    Ok(())
}

pub(super) fn insert_usage_event(
    conn: &Connection,
    event: &NewUsageEvent,
) -> Result<(), StateStoreError> {
    let mut stmt = conn
        .prepare(INSERT_USAGE_SQL)
        .map_err(StateStoreError::Sqlite)?;
    execute_insert_stmt(&mut stmt, event)
}
