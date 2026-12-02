use super::*;
use tempfile::TempDir;

fn sample_lease(id: &str, target: &str, group: Option<&str>, now: i64) -> NewLeaseRequest {
    NewLeaseRequest {
        lease_id: id.to_string(),
        client_name: "oxygen-worker".to_string(),
        route: "oxygen-worker".to_string(),
        mode: LeaseMode::Proxy,
        target_kind: "provider".to_string(),
        target_name: target.to_string(),
        member_name: None,
        resource_group: group.map(str::to_string),
        model: "k3".to_string(),
        model_revision: None,
        protocol: Some("anthropic".to_string()),
        privacy: "cloud_only".to_string(),
        job_id: Some("slice-42".to_string()),
        now_secs: now,
        ttl_secs: 600,
        target_max_sessions: 2,
        member_max_sessions: None,
        group_max_sessions: group.map(|_| 1),
    }
}

#[test]
fn file_backed_store_enables_wal_and_persists_across_reopen() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("state").join("octoroute.sqlite");
    let now = 1_800_000_000;

    {
        let store = StateStore::open(&path).expect("open wal store");
        let mode: String = store
            .lock()
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .expect("journal_mode");
        assert_eq!(mode.to_ascii_lowercase(), "wal");

        store
            .try_acquire_lease(&sample_lease("ls-1", "kimi", None, now))
            .expect("acquire lease");
        store
            .upsert_quota_windows(&[QuotaWindowRecord {
                provider: "kimi".to_string(),
                window_name: "weekly".to_string(),
                used_pct: 48.5,
                resets_at: Some(now + 86_400),
                observed_at: now,
                source: "push".to_string(),
            }])
            .expect("upsert quota");
    }

    let reopened = StateStore::open(&path).expect("reopen wal store");
    let lease = reopened
        .get_lease("ls-1")
        .expect("read lease")
        .expect("lease persisted");
    assert_eq!(lease.target_name, "kimi");
    let windows = reopened
        .provider_quota_windows("kimi")
        .expect("read windows");
    assert_eq!(windows.len(), 1);
    assert!((windows[0].used_pct - 48.5).abs() < f64::EPSILON);
}

#[test]
fn leases_enforce_target_and_resource_group_limits_and_ttl_expiry() {
    let store = StateStore::in_memory().expect("memory store");
    let now = 1_800_000_000;

    store
        .try_acquire_lease(&sample_lease("ls-1", "kimi", None, now))
        .expect("first lane");
    store
        .try_acquire_lease(&sample_lease("ls-2", "kimi", None, now))
        .expect("second lane");
    assert!(matches!(
        store.try_acquire_lease(&sample_lease("ls-3", "kimi", None, now)),
        Err(LeaseAcquireError::TargetBusy)
    ));

    // After TTL expires, a new lease can be acquired cleanly.
    store
        .try_acquire_lease(&sample_lease("ls-3", "kimi", None, now + 601))
        .expect("acquired after expiry");

    // Shared hardware resource group cap (limit = 1 across distinct targets).
    let mut g1 = sample_lease("g-1", "studio-small", Some("studio"), now + 700);
    g1.target_kind = "pool".to_string();
    let mut g2 = sample_lease("g-2", "studio-large", Some("studio"), now + 700);
    g2.target_kind = "pool".to_string();
    store.try_acquire_lease(&g1).expect("first group lane");
    assert!(matches!(
        store.try_acquire_lease(&g2),
        Err(LeaseAcquireError::ResourceGroupBusy)
    ));
}

#[test]
fn cooldowns_backoff_and_overrides_respect_expiry() {
    let store = StateStore::in_memory().expect("memory store");
    let now = 1_800_000_000;

    let first = store
        .record_429_cooldown("provider:kimi", now, None, "http_429")
        .expect("first 429");
    assert_eq!(first.consecutive_429, 1);
    assert_eq!(first.until_ts, now + 15);

    let second = store
        .record_429_cooldown("provider:kimi", now + 20, None, "http_429")
        .expect("second 429");
    assert_eq!(second.consecutive_429, 2);
    assert_eq!(second.until_ts, now + 50);

    let explicit = store
        .record_429_cooldown("provider:kimi", now + 55, Some(120), "retry_after")
        .expect("explicit retry-after");
    assert_eq!(explicit.until_ts, now + 175);
    assert!(
        store
            .active_cooldown("provider:kimi", now + 100)
            .expect("active")
            .is_some()
    );
    assert!(
        store
            .active_cooldown("provider:kimi", now + 175)
            .expect("expired")
            .is_none()
    );

    store
        .set_override(&SetOverrideRequest {
            provider: "kimi".to_string(),
            drained: false,
            admit_cap_pct: Some(90.0),
            hard_cap_pct: Some(95.0),
            expires_at: now + 3_600,
            reason: "pre-reset squeeze".to_string(),
            now_secs: now,
        })
        .expect("set override");
    assert!(
        store
            .active_override("kimi", now + 100)
            .expect("active")
            .is_some()
    );
    assert!(
        store
            .active_override("kimi", now + 3_600)
            .expect("expired")
            .is_none()
    );
}

#[test]
fn usage_ledger_aggregates_filters_reports_on_release_and_prunes() {
    let store = StateStore::in_memory().expect("memory store");
    let now = 1_800_000_000;

    let mut native = sample_lease("ls-codex", "codex-native", None, now);
    native.mode = LeaseMode::Native;
    native.protocol = None;
    store.try_acquire_lease(&native).expect("acquire native");

    let report = LeaseReleaseReport {
        outcome: Some("completed".to_string()),
        input_tokens: 4_000,
        output_tokens: 900,
        cache_read_tokens: 2_500,
        cache_write_tokens: 0,
    };
    let (_, newly_released) = store
        .release_lease("ls-codex", now + 120, Some(&report))
        .expect("release with usage")
        .expect("lease existed");
    assert!(newly_released);

    // Retrying release with the same usage report must be idempotent (no double-counting).
    let (_, second_release) = store
        .release_lease("ls-codex", now + 125, Some(&report))
        .expect("idempotent second release")
        .expect("lease existed");
    assert!(!second_release);

    let lease_totals = store.lease_usage("ls-codex").expect("lease usage");
    assert_eq!(lease_totals.requests, 1);
    assert_eq!(lease_totals.input_tokens, 4_000);
    assert_eq!(lease_totals.output_tokens, 900);
    assert_eq!(lease_totals.cache_read_tokens, 2_500);

    let filtered = store
        .query_usage(&UsageFilter {
            job_id: Some("slice-42".to_string()),
            target: Some("provider:codex-native".to_string()),
            ..UsageFilter::default()
        })
        .expect("filtered query");
    assert_eq!(filtered.totals, lease_totals);
    assert_eq!(filtered.breakdown.len(), 1);

    let pruned = store
        .prune_usage_older_than(now + 121)
        .expect("prune old events");
    assert_eq!(pruned, 1);
    assert_eq!(
        store
            .lease_usage("ls-codex")
            .expect("empty after prune")
            .requests,
        0
    );
}

#[test]
fn state_store_lifecycle_lease_operations_and_active_summaries_are_exact() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("configured.sqlite");
    let now = 1_800_000_000;

    // open_configured distinguishes ":memory:" from file-backed paths, and Debug formats cleanly.
    let mem = StateStore::open_configured(":memory:").expect("memory configured");
    assert!(format!("{mem:?}").contains("StateStore"));
    let mem_mode: String = mem
        .lock()
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .expect("mode");
    assert_ne!(mem_mode.to_ascii_lowercase(), "wal");

    {
        let disk =
            StateStore::open_configured(db_path.to_str().expect("utf8 path")).expect("disk open");
        assert!(db_path.exists());
        // Queue a usage event directly without flushing and prove Drop persists it to SQLite.
        disk.inner.usage_queue.lock().unwrap().push(NewUsageEvent {
            ts: now,
            client_name: "default".to_string(),
            route: "auto".to_string(),
            lease_id: None,
            job_id: Some("drop-flush".to_string()),
            target_kind: "provider".to_string(),
            target_name: "kimi".to_string(),
            member_name: None,
            model: "k3".to_string(),
            protocol: "anthropic".to_string(),
            status_code: 200,
            input_tokens: 17,
            output_tokens: 3,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            duration_ms: 50,
        });
        // Persist drained=true and drained=false overrides to test row_to_override on reopen.
        disk.set_override(&SetOverrideRequest {
            provider: "kimi".to_string(),
            drained: true,
            admit_cap_pct: None,
            hard_cap_pct: None,
            expires_at: now + 3_600,
            reason: "drain".to_string(),
            now_secs: now,
        })
        .expect("set drained override");
        disk.set_override(&SetOverrideRequest {
            provider: "zai".to_string(),
            drained: false,
            admit_cap_pct: Some(85.0),
            hard_cap_pct: Some(90.0),
            expires_at: now + 3_600,
            reason: "lift".to_string(),
            now_secs: now,
        })
        .expect("set non-drained override");
    }

    let reopened = StateStore::open(&db_path).expect("reopen");
    assert_eq!(
        reopened
            .query_usage(&UsageFilter {
                job_id: Some("drop-flush".to_string()),
                ..Default::default()
            })
            .expect("drop-flushed usage")
            .totals
            .input_tokens,
        17
    );
    assert!(
        reopened
            .active_override("kimi", now + 1)
            .expect("ov")
            .expect("present")
            .drained
    );
    assert!(
        !reopened
            .active_override("zai", now + 1)
            .expect("ov")
            .expect("present")
            .drained
    );

    // LeaseMode, LeaseRecord::is_active, duplicate rejection, list/touch/heartbeat/rebind, counts.
    assert_eq!(LeaseMode::Proxy.as_str(), "proxy");
    assert_eq!(LeaseMode::Native.as_str(), "native");

    let store = StateStore::in_memory().expect("memory store");
    let mut l1 = sample_lease("ls-a", "workers", Some("gpu-0"), now);
    l1.target_kind = "pool".to_string();
    l1.group_max_sessions = Some(4);
    l1.target_max_sessions = 4;
    let rec1 = store.try_acquire_lease(&l1).expect("acquire ls-a");
    assert_eq!(rec1.mode, LeaseMode::Proxy);
    assert!(rec1.is_active(rec1.expires_at - 1));
    assert!(!rec1.is_active(rec1.expires_at));
    assert!(matches!(
        store.try_acquire_lease(&l1),
        Err(LeaseAcquireError::DuplicateLease)
    ));

    let mut l2 = sample_lease("ls-b", "workers", Some("gpu-0"), now);
    l2.target_kind = "pool".to_string();
    l2.mode = LeaseMode::Native;
    l2.group_max_sessions = Some(4);
    l2.target_max_sessions = 4;
    store.try_acquire_lease(&l2).expect("acquire ls-b");
    assert_eq!(
        store.get_lease("ls-b").expect("get").expect("some").mode,
        LeaseMode::Native
    );

    let active = store.list_active_leases(now).expect("list active");
    assert_eq!(active.len(), 2);

    let counts = store.active_lease_counts(now).expect("counts");
    assert_eq!(counts.get("pool:workers"), Some(&2));
    let summary = store.active_lease_summary(now).expect("summary");
    assert_eq!(summary.by_target.get("pool:workers"), Some(&2));
    assert_eq!(summary.by_group.get("gpu-0"), Some(&2));

    assert!(store.touch_lease("ls-a", now + 10, 600).expect("touch"));
    assert!(
        !store
            .touch_lease("missing", now + 10, 600)
            .expect("touch missing")
    );
    assert_eq!(
        store
            .get_lease("ls-a")
            .expect("get")
            .expect("some")
            .expires_at,
        now + 610
    );

    let hb = store
        .heartbeat_lease("ls-a", now + 20, 600)
        .expect("heartbeat")
        .expect("present");
    assert_eq!(hb.expires_at, now + 620);
    assert!(
        store
            .heartbeat_lease("missing", now + 20, 600)
            .expect("hb missing")
            .is_none()
    );

    assert!(
        store
            .rebind_lease_target(&RebindLeaseTarget {
                lease_id: "ls-a",
                target_kind: "pool",
                target_name: "workers",
                member_name: Some("worker-1"),
                resource_group: Some("gpu-0"),
                model: "coding-worker-model",
                model_revision: Some("rev-2"),
                now_secs: now + 25,
            })
            .expect("rebind")
    );
    assert!(
        !store
            .rebind_lease_target(&RebindLeaseTarget {
                lease_id: "missing",
                target_kind: "pool",
                target_name: "workers",
                member_name: None,
                resource_group: None,
                model: "m",
                model_revision: None,
                now_secs: now + 25,
            })
            .expect("rebind missing")
    );
    let rebound = store.get_lease("ls-a").expect("get").expect("some");
    assert_eq!(rebound.member_name.as_deref(), Some("worker-1"));

    // Release with zero-token report inserts no usage; each single nonzero token field inserts 1 row + exact duration.
    let (rel_zero, newly) = store
        .release_lease("ls-a", now + 30, Some(&LeaseReleaseReport::default()))
        .expect("release zero")
        .expect("some");
    assert!(newly);
    assert!(!rel_zero.is_active(now + 30));
    assert_eq!(store.lease_usage("ls-a").expect("usage").requests, 0);

    for (idx, report) in [
        LeaseReleaseReport {
            input_tokens: 1,
            ..Default::default()
        },
        LeaseReleaseReport {
            output_tokens: 2,
            ..Default::default()
        },
        LeaseReleaseReport {
            cache_read_tokens: 3,
            ..Default::default()
        },
        LeaseReleaseReport {
            cache_write_tokens: 4,
            ..Default::default()
        },
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("ls-tok-{idx}");
        let mut req = sample_lease(&id, "kimi", None, now);
        req.target_max_sessions = 10;
        store.try_acquire_lease(&req).expect("acquire");
        store
            .release_lease(&id, now + 12, Some(&report))
            .expect("release")
            .expect("some");
        let usage = store.lease_usage(&id).expect("lease usage");
        assert_eq!(usage.requests, 1);
        assert_eq!(usage.total_duration_ms, 12_000);
        assert_eq!(usage.input_tokens, report.input_tokens);
        assert_eq!(usage.output_tokens, report.output_tokens);
        assert_eq!(usage.cache_read_tokens, report.cache_read_tokens);
        assert_eq!(usage.cache_write_tokens, report.cache_write_tokens);
    }
}

#[tokio::test]
async fn cooldown_cache_clear_streak_reset_and_usage_batch_flush_and_prune_loop_work() {
    use std::sync::atomic::Ordering;

    let store = StateStore::in_memory().expect("memory store");
    let now = 1_800_000_000;

    let cd1 = store
        .record_429_cooldown("provider:kimi", now, Some(30), "429")
        .expect("cd1");
    assert_eq!(cd1.consecutive_429, 1);
    assert!(store.with_control_cache(|c| {
        c.active_provider_cooldown("kimi", cd1.until_ts - 1)
            .is_some()
    }));
    assert!(
        store.with_control_cache(|c| c.active_provider_cooldown("kimi", cd1.until_ts).is_none())
    );

    // More than 600s after prior cooldown expired resets consecutive_429 back to 1.
    let cd_after_gap = store
        .record_429_cooldown("provider:kimi", cd1.until_ts + 601, Some(30), "429")
        .expect("cd after gap");
    assert_eq!(cd_after_gap.consecutive_429, 1);

    // clear_cooldown removes active cooldown and is a no-op when absent.
    store.clear_cooldown("provider:kimi").expect("clear");
    assert!(
        store
            .active_cooldown("provider:kimi", cd_after_gap.until_ts - 1)
            .expect("cd")
            .is_none()
    );
    assert!(!store.clear_cooldown("provider:kimi").expect("clear absent"));
    // If a concurrent caller already deleted the SQLite row before cache eviction, `clear_cooldown`
    // must report `false` (`removed == 0`) while still evicting the stale cache entry.
    store.cache_write().cooldowns.insert(
        "provider:kimi".to_string(),
        super::CooldownRecord {
            target_key: "provider:kimi".to_string(),
            until_ts: now + 60,
            reason: "stale_cache".to_string(),
            consecutive_429: 1,
            updated_at: now,
        },
    );
    assert!(
        !store
            .clear_cooldown("provider:kimi")
            .expect("clear already-removed sqlite row")
    );
    assert!(!store.cache_read().cooldowns.contains_key("provider:kimi"));

    // clear_override reports true when deleting an existing row and false when absent.
    store
        .set_override(&SetOverrideRequest {
            provider: "kimi".to_string(),
            drained: false,
            admit_cap_pct: Some(90.0),
            hard_cap_pct: Some(95.0),
            expires_at: now + 3_600,
            reason: "test".to_string(),
            now_secs: now,
        })
        .expect("set ov");
    assert!(store.clear_override("kimi").expect("clear existing"));
    assert!(!store.clear_override("kimi").expect("clear missing"));

    let mk_event = |ts: i64| NewUsageEvent {
        ts,
        client_name: "default".to_string(),
        route: "auto".to_string(),
        lease_id: None,
        job_id: Some("batch".to_string()),
        target_kind: "provider".to_string(),
        target_name: "kimi".to_string(),
        member_name: None,
        model: "k3".to_string(),
        protocol: "anthropic".to_string(),
        status_code: 200,
        input_tokens: 1,
        output_tokens: 1,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        duration_ms: 1,
    };

    // Background flusher drains pending usage without a reader flush.
    store.enqueue_usage(mk_event(now));
    for _ in 0..40 {
        if store.inner.usage_queue.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        store.inner.usage_queue.lock().unwrap().is_empty(),
        "background flusher must drain usage_queue"
    );

    // Synchronous backpressure flush triggers only at >= 512 pending events, not at 1.
    store.inner.flusher_scheduled.store(true, Ordering::SeqCst);
    store.enqueue_usage(mk_event(now));
    assert_eq!(store.inner.usage_queue.lock().unwrap().len(), 1);
    for _ in 1..512 {
        store.enqueue_usage(mk_event(now));
    }
    assert!(
        store.inner.usage_queue.lock().unwrap().is_empty(),
        "512th pending event must synchronously flush"
    );
    store.inner.flusher_scheduled.store(false, Ordering::SeqCst);

    // Prune loop must continue past an exact 1,000-row batch boundary.
    {
        let mut conn = store.lock();
        let tx = conn.transaction().expect("tx");
        for _ in 0..1_001 {
            super::usage::insert_usage_event(&tx, &mk_event(now - 10_000)).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let pruned = store
        .prune_usage_older_than(now - 1)
        .expect("prune 1001 rows");
    assert_eq!(pruned, 1_001);
}
