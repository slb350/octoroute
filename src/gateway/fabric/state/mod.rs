//! Embedded SQLite (WAL mode) state store for leases, quotas, cooldowns, overrides, and usage.

mod leases;
mod quota;
mod usage;

#[cfg(test)]
mod leases_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod usage_tests;

pub use leases::LeaseMode;
pub(crate) use leases::{
    LeaseAcquireError, LeaseRecord, LeaseReleaseReport, NewLeaseRequest, RebindLeaseTarget,
};
pub(crate) use quota::{
    ControlStateCache, CooldownRecord, OverrideRecord, QuotaWindowRecord, SetOverrideRequest,
};
pub(crate) use usage::{NewUsageEvent, UsageAggregate, UsageFilter, UsageSummary};

use rusqlite::Connection;
use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, atomic::AtomicBool},
};
use thiserror::Error;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS leases (
    lease_id TEXT PRIMARY KEY,
    client_name TEXT NOT NULL,
    route TEXT NOT NULL,
    mode TEXT NOT NULL,
    target_kind TEXT NOT NULL,
    target_name TEXT NOT NULL,
    member_name TEXT,
    resource_group TEXT,
    model TEXT NOT NULL,
    model_revision TEXT,
    protocol TEXT,
    privacy TEXT NOT NULL,
    job_id TEXT,
    created_at INTEGER NOT NULL,
    last_activity_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    released_at INTEGER,
    outcome TEXT
);

CREATE INDEX IF NOT EXISTS idx_leases_active_target
    ON leases (target_kind, target_name, released_at, expires_at);

CREATE INDEX IF NOT EXISTS idx_leases_active_group
    ON leases (resource_group, released_at, expires_at);

CREATE INDEX IF NOT EXISTS idx_leases_open_target
    ON leases (target_kind, target_name, expires_at)
    WHERE released_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_leases_open_group
    ON leases (resource_group, expires_at)
    WHERE released_at IS NULL AND resource_group IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_leases_open_expires
    ON leases (expires_at, target_kind, target_name, resource_group)
    WHERE released_at IS NULL;

CREATE TABLE IF NOT EXISTS quota_snapshots (
    provider TEXT NOT NULL,
    window_name TEXT NOT NULL,
    used_pct REAL NOT NULL,
    resets_at INTEGER,
    observed_at INTEGER NOT NULL,
    source TEXT NOT NULL,
    PRIMARY KEY (provider, window_name)
);

CREATE TABLE IF NOT EXISTS cooldowns (
    target_key TEXT PRIMARY KEY,
    until_ts INTEGER NOT NULL,
    reason TEXT NOT NULL,
    consecutive_429 INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS overrides (
    provider TEXT PRIMARY KEY,
    drained INTEGER NOT NULL,
    admit_cap_pct REAL,
    hard_cap_pct REAL,
    expires_at INTEGER NOT NULL,
    reason TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts INTEGER NOT NULL,
    client_name TEXT NOT NULL,
    route TEXT NOT NULL,
    lease_id TEXT,
    job_id TEXT,
    target_kind TEXT NOT NULL,
    target_name TEXT NOT NULL,
    member_name TEXT,
    model TEXT NOT NULL,
    protocol TEXT NOT NULL,
    status_code INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    cache_write_tokens INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_usage_events_ts ON usage_events (ts);
CREATE INDEX IF NOT EXISTS idx_usage_events_lease ON usage_events (lease_id);
CREATE INDEX IF NOT EXISTS idx_usage_events_job ON usage_events (job_id);
CREATE INDEX IF NOT EXISTS idx_usage_events_target ON usage_events (target_kind, target_name);
CREATE INDEX IF NOT EXISTS idx_usage_events_client ON usage_events (client_name, ts);
"#;

/// Shared inner state for [`StateStore`].
///
/// Lock ordering invariant (never invert):
///   `conn` -> `cache` (write)
///   `conn` -> `usage_queue`
/// Never acquire `conn` while holding `cache` or `usage_queue`.
pub(super) struct StateStoreInner {
    pub(super) conn: Mutex<Connection>,
    pub(super) cache: RwLock<ControlStateCache>,
    pub(super) usage_queue: Mutex<Vec<NewUsageEvent>>,
    pub(super) flusher_scheduled: AtomicBool,
}

impl Drop for StateStoreInner {
    fn drop(&mut self) {
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = usage::flush_usage_queue_locked(&mut conn, &self.usage_queue);
    }
}

/// Thread-safe handle to Octoroute's SQLite WAL state database.
#[derive(Clone)]
pub struct StateStore {
    pub(super) inner: Arc<StateStoreInner>,
}

impl std::fmt::Debug for StateStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("StateStore").finish_non_exhaustive()
    }
}

impl StateStore {
    /// Open or create a file-backed SQLite WAL database.
    pub fn open(path: &Path) -> Result<Self, StateStoreError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(StateStoreError::CreateDirectory)?;
        }
        let conn = Connection::open(path).map_err(StateStoreError::Sqlite)?;
        Self::from_connection(conn, true)
    }

    /// Open an isolated in-memory SQLite database (primarily for tests).
    pub fn in_memory() -> Result<Self, StateStoreError> {
        let conn = Connection::open_in_memory().map_err(StateStoreError::Sqlite)?;
        Self::from_connection(conn, false)
    }

    /// Open `:memory:` when `path` is `:memory:`, otherwise open on disk.
    pub fn open_configured(path: &str) -> Result<Self, StateStoreError> {
        if path == ":memory:" {
            Self::in_memory()
        } else {
            Self::open(Path::new(path))
        }
    }

    fn from_connection(conn: Connection, file_backed: bool) -> Result<Self, StateStoreError> {
        configure_connection(&conn, file_backed)?;
        let cache = quota::hydrate_control_cache(&conn)?;
        Ok(Self {
            inner: Arc::new(StateStoreInner {
                conn: Mutex::new(conn),
                cache: RwLock::new(cache),
                usage_queue: Mutex::new(Vec::new()),
                flusher_scheduled: AtomicBool::new(false),
            }),
        })
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Connection> {
        self.inner
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn cache_read(&self) -> RwLockReadGuard<'_, ControlStateCache> {
        self.inner
            .cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn cache_write(&self) -> RwLockWriteGuard<'_, ControlStateCache> {
        self.inner
            .cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn configure_connection(conn: &Connection, file_backed: bool) -> Result<(), StateStoreError> {
    conn.pragma_update(None, "busy_timeout", 5_000)
        .map_err(StateStoreError::Sqlite)?;
    if file_backed {
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(StateStoreError::Sqlite)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(StateStoreError::Sqlite)?;
    }
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(StateStoreError::Sqlite)?;
    conn.execute_batch(SCHEMA_SQL)
        .map_err(StateStoreError::Sqlite)?;
    Ok(())
}

/// Safe persistence errors that never expose sensitive payload text.
#[derive(Debug, Error)]
pub enum StateStoreError {
    #[error("could not create parent directory for state database")]
    CreateDirectory(#[source] std::io::Error),
    #[error("state database operation failed")]
    Sqlite(#[source] rusqlite::Error),
}
