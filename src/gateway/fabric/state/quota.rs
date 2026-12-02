//! Persistent quota snapshots, reactive 429 cooldowns, and TTL runtime overrides
//! backed by a write-through in-memory `RwLock` cache.

use super::{StateStore, StateStoreError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::BTreeMap;

/// Maximum automatic backoff when a 429 response includes no Retry-After header.
const MAX_DEFAULT_429_BACKOFF_SECS: u64 = 300;
/// Base backoff for the first headerless 429.
const BASE_429_BACKOFF_SECS: u64 = 15;

/// One persisted quota observation for `(provider, window_name)`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QuotaWindowRecord {
    pub(crate) provider: String,
    pub(crate) window_name: String,
    pub(crate) used_pct: f64,
    pub(crate) resets_at: Option<i64>,
    pub(crate) observed_at: i64,
    pub(crate) source: String,
}

/// Active reactive cooldown for a target (`provider:<name>` or `pool:<name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CooldownRecord {
    pub(crate) target_key: String,
    pub(crate) until_ts: i64,
    pub(crate) reason: String,
    pub(crate) consecutive_429: u32,
    pub(crate) updated_at: i64,
}

/// Persisted TTL-bounded operator override for one provider.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OverrideRecord {
    pub(crate) provider: String,
    pub(crate) drained: bool,
    pub(crate) admit_cap_pct: Option<f64>,
    pub(crate) hard_cap_pct: Option<f64>,
    pub(crate) expires_at: i64,
    pub(crate) reason: String,
    pub(crate) updated_at: i64,
}

/// Parameters for setting an ephemeral provider override.
#[derive(Debug, Clone)]
pub(crate) struct SetOverrideRequest {
    pub(crate) provider: String,
    pub(crate) drained: bool,
    pub(crate) admit_cap_pct: Option<f64>,
    pub(crate) hard_cap_pct: Option<f64>,
    pub(crate) expires_at: i64,
    pub(crate) reason: String,
    pub(crate) now_secs: i64,
}

/// Write-through in-memory mirror of the small control-state tables.
///
/// Cooldown rows remain in the map after `until_ts` expires until `clear_cooldown`
/// deletes them, matching SQLite so `consecutive_429` streaks survive expiry
/// while reads filter `until_ts > now_secs`.
#[derive(Default)]
pub(crate) struct ControlStateCache {
    pub(crate) quotas: BTreeMap<String, Vec<QuotaWindowRecord>>,
    pub(crate) cooldowns: BTreeMap<String, CooldownRecord>,
    pub(crate) overrides: BTreeMap<String, OverrideRecord>,
}

impl ControlStateCache {
    /// Borrow recorded quota windows for `provider`.
    pub(crate) fn quota_windows(&self, provider: &str) -> &[QuotaWindowRecord] {
        self.quotas.get(provider).map_or(&[][..], Vec::as_slice)
    }

    /// Borrow the active cooldown for `provider:<name>` if unexpired at `now_secs`.
    pub(crate) fn active_provider_cooldown(
        &self,
        provider: &str,
        now_secs: i64,
    ) -> Option<&CooldownRecord> {
        // Avoid allocating when the cooldown table is empty (the common case).
        if self.cooldowns.is_empty() {
            return None;
        }
        let target_key = format!("provider:{provider}");
        self.cooldowns
            .get(&target_key)
            .filter(|cd| cd.until_ts > now_secs)
    }

    /// Borrow the active override for `provider` if unexpired at `now_secs`.
    pub(crate) fn active_override(&self, provider: &str, now_secs: i64) -> Option<&OverrideRecord> {
        self.overrides
            .get(provider)
            .filter(|ov| ov.expires_at > now_secs)
    }
}

pub(super) fn hydrate_control_cache(
    conn: &Connection,
) -> Result<ControlStateCache, StateStoreError> {
    let mut cache = ControlStateCache::default();

    {
        let mut stmt = conn
            .prepare(
                "SELECT provider, window_name, used_pct, resets_at, observed_at, source
                 FROM quota_snapshots
                 ORDER BY provider ASC, window_name ASC",
            )
            .map_err(StateStoreError::Sqlite)?;
        let rows = stmt
            .query_map([], row_to_quota)
            .map_err(StateStoreError::Sqlite)?;
        for row in rows {
            let record = row.map_err(StateStoreError::Sqlite)?;
            cache
                .quotas
                .entry(record.provider.clone())
                .or_default()
                .push(record);
        }
    }

    {
        let mut stmt = conn
            .prepare(
                "SELECT target_key, until_ts, reason, consecutive_429, updated_at
                 FROM cooldowns",
            )
            .map_err(StateStoreError::Sqlite)?;
        let rows = stmt
            .query_map([], row_to_cooldown)
            .map_err(StateStoreError::Sqlite)?;
        for row in rows {
            let record = row.map_err(StateStoreError::Sqlite)?;
            cache.cooldowns.insert(record.target_key.clone(), record);
        }
    }

    {
        let mut stmt = conn
            .prepare(
                "SELECT provider, drained, admit_cap_pct, hard_cap_pct, expires_at, reason, updated_at
                 FROM overrides",
            )
            .map_err(StateStoreError::Sqlite)?;
        let rows = stmt
            .query_map([], row_to_override)
            .map_err(StateStoreError::Sqlite)?;
        for row in rows {
            let record = row.map_err(StateStoreError::Sqlite)?;
            cache.overrides.insert(record.provider.clone(), record);
        }
    }

    Ok(cache)
}

impl StateStore {
    /// Run a read-only closure directly against the in-memory control-state cache (zero SQLite lock).
    pub(crate) fn with_control_cache<R>(&self, f: impl FnOnce(&ControlStateCache) -> R) -> R {
        let cache = self.cache_read();
        f(&cache)
    }

    /// Upsert one or more quota window snapshots for a provider atomically.
    pub(crate) fn upsert_quota_windows(
        &self,
        records: &[QuotaWindowRecord],
    ) -> Result<(), StateStoreError> {
        let mut conn = self.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StateStoreError::Sqlite)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO quota_snapshots (
                        provider, window_name, used_pct, resets_at, observed_at, source
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                    ON CONFLICT(provider, window_name) DO UPDATE SET
                        used_pct = excluded.used_pct,
                        resets_at = excluded.resets_at,
                        observed_at = excluded.observed_at,
                        source = excluded.source",
                )
                .map_err(StateStoreError::Sqlite)?;
            for record in records {
                stmt.execute(params![
                    record.provider,
                    record.window_name,
                    record.used_pct,
                    record.resets_at,
                    record.observed_at,
                    record.source,
                ])
                .map_err(StateStoreError::Sqlite)?;
            }
        }
        tx.commit().map_err(StateStoreError::Sqlite)?;

        // Update write-through cache while still holding `conn` (lock order: conn -> cache).
        let mut cache = self.cache_write();
        for record in records {
            let entry = cache.quotas.entry(record.provider.clone()).or_default();
            if let Some(existing) = entry
                .iter_mut()
                .find(|w| w.window_name == record.window_name)
            {
                *existing = record.clone();
            } else {
                entry.push(record.clone());
                entry.sort_by(|a, b| a.window_name.cmp(&b.window_name));
            }
        }
        Ok(())
    }

    /// Read all recorded quota windows for one provider (served from cache).
    pub(crate) fn provider_quota_windows(
        &self,
        provider: &str,
    ) -> Result<Vec<QuotaWindowRecord>, StateStoreError> {
        Ok(self.cache_read().quota_windows(provider).to_vec())
    }

    /// Record a 429 cooldown for `target_key`, honoring `retry_after_secs` or applying bounded backoff.
    pub(crate) fn record_429_cooldown(
        &self,
        target_key: &str,
        now_secs: i64,
        retry_after_secs: Option<u64>,
        reason: &str,
    ) -> Result<CooldownRecord, StateStoreError> {
        let mut conn = self.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StateStoreError::Sqlite)?;
        let previous: Option<(i64, u32)> = tx
            .query_row(
                "SELECT until_ts, consecutive_429 FROM cooldowns WHERE target_key = ?1",
                params![target_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(StateStoreError::Sqlite)?;

        let consecutive = match previous {
            // Reset streak only if the prior cooldown expired over 10 minutes ago.
            Some((until_ts, count)) if now_secs.saturating_sub(until_ts) <= 600 => {
                count.saturating_add(1)
            }
            _ => 1,
        };
        let delay_secs = retry_after_secs.unwrap_or_else(|| {
            let shift = consecutive.saturating_sub(1).min(5);
            BASE_429_BACKOFF_SECS
                .saturating_mul(1u64 << shift)
                .min(MAX_DEFAULT_429_BACKOFF_SECS)
        });
        let until_ts = now_secs.saturating_add(i64::try_from(delay_secs.max(1)).unwrap_or(60));
        tx.execute(
            "INSERT INTO cooldowns (target_key, until_ts, reason, consecutive_429, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(target_key) DO UPDATE SET
                until_ts = excluded.until_ts,
                reason = excluded.reason,
                consecutive_429 = excluded.consecutive_429,
                updated_at = excluded.updated_at",
            params![target_key, until_ts, reason, consecutive, now_secs],
        )
        .map_err(StateStoreError::Sqlite)?;
        tx.commit().map_err(StateStoreError::Sqlite)?;

        let record = CooldownRecord {
            target_key: target_key.to_string(),
            until_ts,
            reason: reason.to_string(),
            consecutive_429: consecutive,
            updated_at: now_secs,
        };
        self.cache_write()
            .cooldowns
            .insert(target_key.to_string(), record.clone());
        Ok(record)
    }

    /// Clear any persisted cooldown row (fast no-op returning `false` when absent).
    pub(crate) fn clear_cooldown(&self, target_key: &str) -> Result<bool, StateStoreError> {
        if !self.cache_read().cooldowns.contains_key(target_key) {
            return Ok(false);
        }
        let conn = self.lock();
        let removed = conn
            .execute(
                "DELETE FROM cooldowns WHERE target_key = ?1",
                params![target_key],
            )
            .map_err(StateStoreError::Sqlite)?;
        self.cache_write().cooldowns.remove(target_key);
        Ok(removed > 0)
    }

    /// Return the active cooldown for `target_key` if it has not yet expired (served from cache).
    #[cfg(test)]
    pub(crate) fn active_cooldown(
        &self,
        target_key: &str,
        now_secs: i64,
    ) -> Result<Option<CooldownRecord>, StateStoreError> {
        Ok(self
            .cache_read()
            .cooldowns
            .get(target_key)
            .filter(|cd| cd.until_ts > now_secs)
            .cloned())
    }

    /// Persist a TTL-bounded runtime override for one provider.
    pub(crate) fn set_override(
        &self,
        req: &SetOverrideRequest,
    ) -> Result<OverrideRecord, StateStoreError> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO overrides (
                provider, drained, admit_cap_pct, hard_cap_pct, expires_at, reason, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(provider) DO UPDATE SET
                drained = excluded.drained,
                admit_cap_pct = excluded.admit_cap_pct,
                hard_cap_pct = excluded.hard_cap_pct,
                expires_at = excluded.expires_at,
                reason = excluded.reason,
                updated_at = excluded.updated_at",
            params![
                req.provider,
                i64::from(req.drained),
                req.admit_cap_pct,
                req.hard_cap_pct,
                req.expires_at,
                req.reason,
                req.now_secs,
            ],
        )
        .map_err(StateStoreError::Sqlite)?;

        let record = OverrideRecord {
            provider: req.provider.clone(),
            drained: req.drained,
            admit_cap_pct: req.admit_cap_pct,
            hard_cap_pct: req.hard_cap_pct,
            expires_at: req.expires_at,
            reason: req.reason.clone(),
            updated_at: req.now_secs,
        };
        self.cache_write()
            .overrides
            .insert(req.provider.clone(), record.clone());
        Ok(record)
    }

    /// Clear any runtime override for `provider`.
    pub(crate) fn clear_override(&self, provider: &str) -> Result<bool, StateStoreError> {
        let conn = self.lock();
        let removed = conn
            .execute(
                "DELETE FROM overrides WHERE provider = ?1",
                params![provider],
            )
            .map_err(StateStoreError::Sqlite)?;
        self.cache_write().overrides.remove(provider);
        Ok(removed > 0)
    }

    /// Fetch the active (unexpired) override for `provider` (served from cache).
    #[cfg(test)]
    pub(crate) fn active_override(
        &self,
        provider: &str,
        now_secs: i64,
    ) -> Result<Option<OverrideRecord>, StateStoreError> {
        Ok(self
            .cache_read()
            .active_override(provider, now_secs)
            .cloned())
    }
}

fn row_to_quota(row: &rusqlite::Row<'_>) -> rusqlite::Result<QuotaWindowRecord> {
    Ok(QuotaWindowRecord {
        provider: row.get(0)?,
        window_name: row.get(1)?,
        used_pct: row.get(2)?,
        resets_at: row.get(3)?,
        observed_at: row.get(4)?,
        source: row.get(5)?,
    })
}

fn row_to_cooldown(row: &rusqlite::Row<'_>) -> rusqlite::Result<CooldownRecord> {
    Ok(CooldownRecord {
        target_key: row.get(0)?,
        until_ts: row.get(1)?,
        reason: row.get(2)?,
        consecutive_429: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

fn row_to_override(row: &rusqlite::Row<'_>) -> rusqlite::Result<OverrideRecord> {
    let drained: i64 = row.get(1)?;
    Ok(OverrideRecord {
        provider: row.get(0)?,
        drained: drained != 0,
        admit_cap_pct: row.get(2)?,
        hard_cap_pct: row.get(3)?,
        expires_at: row.get(4)?,
        reason: row.get(5)?,
        updated_at: row.get(6)?,
    })
}
