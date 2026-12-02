use super::*;

fn pool_lease(
    id: &str,
    pool: &str,
    member: Option<&str>,
    now: i64,
    member_max_sessions: Option<usize>,
) -> NewLeaseRequest {
    NewLeaseRequest {
        lease_id: id.to_string(),
        client_name: "oxygen-worker".to_string(),
        route: "worker".to_string(),
        mode: LeaseMode::Proxy,
        target_kind: "pool".to_string(),
        target_name: pool.to_string(),
        member_name: member.map(str::to_string),
        resource_group: Some("studio".to_string()),
        model: "qwen-32b".to_string(),
        model_revision: None,
        protocol: Some("openai".to_string()),
        privacy: "local_only".to_string(),
        job_id: Some("slice-1".to_string()),
        now_secs: now,
        ttl_secs: 600,
        target_max_sessions: 10,
        member_max_sessions,
        group_max_sessions: Some(10),
    }
}

#[test]
fn member_session_cap_enforces_per_member_limits_and_expiry_boundaries() {
    let store = StateStore::in_memory().expect("memory store");
    let now = 1_800_000_000;

    // Limit of 0 rejects immediately when member_name is present.
    assert!(matches!(
        store.try_acquire_lease(&pool_lease("ls-zero", "workers", Some("m1"), now, Some(0))),
        Err(LeaseAcquireError::MemberBusy)
    ));

    // Acquire 1 active lease on workers/m1 with cap = 2.
    store
        .try_acquire_lease(&pool_lease("ls-1", "workers", Some("m1"), now, Some(2)))
        .expect("first m1 lease");
    // 1 < 2: second lease succeeds.
    store
        .try_acquire_lease(&pool_lease("ls-2", "workers", Some("m1"), now, Some(2)))
        .expect("second m1 lease");
    // 2 >= 2: third lease on same pool+member is rejected as MemberBusy.
    assert!(matches!(
        store.try_acquire_lease(&pool_lease("ls-3", "workers", Some("m1"), now, Some(2))),
        Err(LeaseAcquireError::MemberBusy)
    ));

    // Distinct member on same pool is unaffected.
    store
        .try_acquire_lease(&pool_lease("ls-m2", "workers", Some("m2"), now, Some(1)))
        .expect("distinct member succeeds");

    // Same member name on a distinct pool is unaffected.
    store
        .try_acquire_lease(&pool_lease(
            "ls-other-pool",
            "supervisors",
            Some("m1"),
            now,
            Some(1),
        ))
        .expect("distinct pool with same member name succeeds");

    // Same target_name and member_name with distinct target_kind is unaffected.
    let mut other_kind = pool_lease("ls-other-kind", "workers", Some("m1"), now, Some(1));
    other_kind.target_kind = "provider".to_string();
    other_kind.resource_group = None;
    store
        .try_acquire_lease(&other_kind)
        .expect("distinct target_kind with same name and member succeeds");

    // When member_name is None or member_max_sessions is None, member cap does not block.
    store
        .try_acquire_lease(&pool_lease("ls-nomem", "workers", None, now, Some(0)))
        .expect("none member skips member check");
    store
        .try_acquire_lease(&pool_lease("ls-nocap", "workers", Some("m1"), now, None))
        .expect("none cap skips member check");

    // Releasing one m1 lease frees capacity (released_at IS NOT NULL excluded).
    store
        .release_lease("ls-1", now + 10, None)
        .expect("release")
        .expect("present");
    // Note ls-nocap is also on m1, so active count on m1 is 2 (ls-2, ls-nocap).
    assert!(matches!(
        store.try_acquire_lease(&pool_lease(
            "ls-4",
            "workers",
            Some("m1"),
            now + 11,
            Some(2)
        )),
        Err(LeaseAcquireError::MemberBusy)
    ));
    // Releasing ls-nocap brings m1 down to 1 active lease.
    store
        .release_lease("ls-nocap", now + 12, None)
        .expect("release")
        .expect("present");
    store
        .try_acquire_lease(&pool_lease(
            "ls-4",
            "workers",
            Some("m1"),
            now + 13,
            Some(2),
        ))
        .expect("freed capacity after release");

    // At exact expiry timestamp (expires_at == now_secs), expired leases no longer count.
    // ls-2 expires at now + 600, ls-4 expires at now + 613.
    store
        .try_acquire_lease(&pool_lease(
            "ls-exp",
            "workers",
            Some("m1"),
            now + 600,
            Some(2),
        ))
        .expect("expired lease at exact boundary no longer counts");
}

#[test]
fn active_pool_member_counts_and_summary_respect_pool_isolation_release_and_expiry_boundary() {
    let store = StateStore::in_memory().expect("memory store");
    let now = 1_800_000_000;

    // Two active leases on workers/m1 (expires at now + 600) and one on workers/m2 (expires at now + 601).
    store
        .try_acquire_lease(&pool_lease("p-1", "workers", Some("m1"), now, None))
        .expect("p-1");
    store
        .try_acquire_lease(&pool_lease("p-2", "workers", Some("m1"), now, None))
        .expect("p-2");
    let mut p3 = pool_lease("p-3", "workers", Some("m2"), now, None);
    p3.ttl_secs = 601;
    store.try_acquire_lease(&p3).expect("p-3");
    store
        .try_acquire_lease(&pool_lease("p-none", "workers", None, now, None))
        .expect("p-none");

    // Second pool ("supervisor") must stay isolated from "workers" counts.
    store
        .try_acquire_lease(&pool_lease("s-1", "supervisor", Some("m1"), now, None))
        .expect("s-1");

    // Released and expired leases must not appear in counts.
    store
        .try_acquire_lease(&pool_lease("p-rel", "workers", Some("m2"), now, None))
        .expect("p-rel");
    store
        .release_lease("p-rel", now + 1, None)
        .expect("release");
    let mut expired = pool_lease("p-exp", "workers", Some("m2"), now - 700, None);
    expired.ttl_secs = 600;
    store.try_acquire_lease(&expired).expect("p-exp");

    // Provider lease even with member_name = Some(...) must NOT populate pool member counts.
    let mut prov = pool_lease("prov-1", "kimi", Some("m1"), now, None);
    prov.target_kind = "provider".to_string();
    prov.resource_group = None;
    store.try_acquire_lease(&prov).expect("prov-1");

    let summary = store.active_lease_summary(now + 2).expect("summary");
    assert_eq!(summary.by_target.get("pool:workers"), Some(&4));
    assert_eq!(summary.by_target.get("pool:supervisor"), Some(&1));
    assert_eq!(summary.by_target.get("provider:kimi"), Some(&1));
    assert_eq!(summary.by_group.get("studio"), Some(&5));

    let workers_counts = store
        .active_pool_member_counts("workers", now + 2)
        .expect("workers counts");
    assert_eq!(workers_counts.get("m1"), Some(&2));
    assert_eq!(workers_counts.get("m2"), Some(&1));
    assert_eq!(workers_counts.len(), 2);

    let supervisor_counts = store
        .active_pool_member_counts("supervisor", now + 2)
        .expect("supervisor counts");
    assert_eq!(supervisor_counts.get("m1"), Some(&1));
    assert_eq!(supervisor_counts.len(), 1);

    // Exact expiry boundary at `now + 600`:
    // p-1, p-2 (expires_at == now + 600) are excluded; p-3 (expires_at == now + 601 == check_now + 1) is included!
    let at_boundary = store
        .active_pool_member_counts("workers", now + 600)
        .expect("boundary counts");
    assert_eq!(at_boundary.get("m1"), None);
    assert_eq!(at_boundary.get("m2"), Some(&1));
}

#[test]
fn prune_inactive_leases_older_than_respects_boundaries_and_batches() {
    let store = StateStore::in_memory().expect("memory store");
    let cutoff = 1_800_001_000;

    // 1. Released with released_at == cutoff - 1 -> PRUNED.
    let mut rel_old = pool_lease("rel-old", "workers", Some("m1"), cutoff - 1_000, None);
    rel_old.target_max_sessions = 2_000;
    rel_old.group_max_sessions = None;
    store.try_acquire_lease(&rel_old).expect("rel-old");
    store
        .release_lease("rel-old", cutoff - 1, None)
        .expect("release rel-old");

    // 2. Released with released_at == cutoff -> KEPT (even if expires_at < cutoff!).
    let mut rel_exact = pool_lease("rel-exact", "workers", Some("m1"), cutoff - 1_000, None);
    rel_exact.ttl_secs = 10; // expires_at = cutoff - 990 < cutoff
    rel_exact.target_max_sessions = 2_000;
    rel_exact.group_max_sessions = None;
    store.try_acquire_lease(&rel_exact).expect("rel-exact");
    store
        .release_lease("rel-exact", cutoff, None)
        .expect("release rel-exact");

    // 3. Unreleased with expires_at == cutoff - 1 -> PRUNED.
    let mut exp_old = pool_lease("exp-old", "workers", Some("m1"), cutoff - 601, None);
    exp_old.ttl_secs = 600; // expires_at = cutoff - 1
    exp_old.target_max_sessions = 2_000;
    exp_old.group_max_sessions = None;
    store.try_acquire_lease(&exp_old).expect("exp-old");

    // 4. Unreleased with expires_at == cutoff -> KEPT.
    let mut exp_exact = pool_lease("exp-exact", "workers", Some("m1"), cutoff - 600, None);
    exp_exact.ttl_secs = 600; // expires_at = cutoff
    exp_exact.target_max_sessions = 2_000;
    exp_exact.group_max_sessions = None;
    store.try_acquire_lease(&exp_exact).expect("exp-exact");

    // 5. Unreleased active lease with expires_at > cutoff -> KEPT.
    let mut active = pool_lease("active", "workers", Some("m1"), cutoff, None);
    active.ttl_secs = 600;
    active.target_max_sessions = 2_000;
    active.group_max_sessions = None;
    store.try_acquire_lease(&active).expect("active");

    let pruned = store
        .prune_inactive_leases_older_than(cutoff)
        .expect("prune boundary rows");
    assert_eq!(pruned, 2);
    assert!(store.get_lease("rel-old").expect("get").is_none());
    assert!(store.get_lease("exp-old").expect("get").is_none());
    assert!(store.get_lease("rel-exact").expect("get").is_some());
    assert!(store.get_lease("exp-exact").expect("get").is_some());
    assert!(store.get_lease("active").expect("get").is_some());

    // Batch loop continues past 1,000 rows: insert 1,001 expired rows in one transaction.
    {
        let mut conn = store.lock();
        let tx = conn.transaction().expect("tx");
        for idx in 0..1_001 {
            tx.execute(
                "INSERT INTO leases (
                    lease_id, client_name, route, mode, target_kind, target_name,
                    member_name, resource_group, model, model_revision, protocol,
                    privacy, job_id, created_at, last_activity_at, expires_at,
                    released_at, outcome
                ) VALUES (
                    ?1, 'c', 'worker', 'proxy', 'pool', 'workers',
                    NULL, NULL, 'qwen', NULL, 'openai',
                    'local_only', NULL, ?2, ?2, ?3,
                    NULL, NULL
                )",
                rusqlite::params![format!("bulk-{idx}"), cutoff - 1_000, cutoff - 10],
            )
            .expect("insert bulk lease");
        }
        tx.commit().expect("commit");
    }

    let pruned_bulk = store
        .prune_inactive_leases_older_than(cutoff)
        .expect("prune 1001 rows");
    assert_eq!(pruned_bulk, 1_001);
    assert!(store.get_lease("active").expect("get").is_some());
}
