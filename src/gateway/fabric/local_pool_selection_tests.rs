//! Member selection: rotation, priority, and least-loaded ordering.

use super::local_pool_tests::{
    EmptyEnvironment, lease, mount_available, mount_ready, request, worker_pool,
};
use super::{LlamaCppPool, PoolAdmissionState};
use serde_json::json;
use std::collections::BTreeSet;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[tokio::test]
async fn three_held_leases_fill_three_independent_workers() {
    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    for server in &servers {
        mount_ready(server, 10_000, 8_000).await;
    }
    let pool = LlamaCppPool::new(&worker_pool(&servers), &EmptyEnvironment).expect("pool");

    let first = lease(pool.try_admit(&request(8_000)).await.expect("first"));
    let second = lease(pool.try_admit(&request(8_000)).await.expect("second"));
    let third = lease(pool.try_admit(&request(8_000)).await.expect("third"));
    let members = BTreeSet::from([
        first.member().to_string(),
        second.member().to_string(),
        third.member().to_string(),
    ]);
    assert_eq!(members.len(), 3);

    let fourth = pool.try_admit(&request(8_000)).await.expect("fourth");
    assert_eq!(fourth.state(), PoolAdmissionState::Busy);
}

#[tokio::test]
async fn unhealthy_member_is_skipped_before_disclosing_to_next_local_member() {
    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&servers[0])
        .await;
    Mock::given(method("GET"))
        .and(path("/slots"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"is_processing": false}])))
        .expect(1)
        .mount(&servers[0])
        .await;
    mount_ready(&servers[1], 20_000, 16_000).await;

    let pool = LlamaCppPool::new(&worker_pool(&servers), &EmptyEnvironment).expect("pool");
    let lease = lease(pool.try_admit(&request(16_000)).await.expect("admission"));
    assert_eq!(lease.member(), "worker-1");
}

/// Member `priority` sorts ascending: a lower number is preferred. This is the
/// production selection path, not a parallel copy of its ordering rules.
#[tokio::test]
async fn lower_priority_number_is_preferred_over_rotation() {
    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    for server in &servers {
        mount_available(server, 20_000).await;
    }
    let mut config = worker_pool(&servers);
    // worker-2 is the least preferred by rotation and the most preferred by
    // priority, so only priority can explain selecting it first.
    config.members[0].priority = 100;
    config.members[1].priority = 100;
    config.members[2].priority = 10;
    let pool = LlamaCppPool::new(&config, &EmptyEnvironment).expect("pool");

    let lease = lease(pool.try_admit(&request(16_000)).await.expect("admission"));
    assert_eq!(lease.member(), "worker-2");
}

/// Least-loaded selection: a member already serving a request must lose to an
/// idle one even when rotation would pick it first.
///
/// Rotation has to point AT the busy member for this to discriminate. `try_admit`
/// advances the cursor past whatever it just picked, so the sequence below walks
/// the cursor all the way around back to the member that is still holding a
/// lease. Deleting the in-flight term from the sort key in `candidates` makes
/// rotation decide, and this test then fails.
#[tokio::test]
async fn busier_member_loses_to_an_idle_one_even_when_rotation_favours_it() {
    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    for server in &servers {
        mount_available(server, 20_000).await;
    }
    // worker-0 keeps spare capacity so it stays selectable while holding a lease;
    // load, not capacity, is what must exclude it.
    let mut config = worker_pool(&servers);
    config.members[0].max_in_flight = 3;
    let pool = LlamaCppPool::new(&config, &EmptyEnvironment).expect("pool");

    let held = lease(pool.try_admit(&request(16_000)).await.expect("admission"));
    assert_eq!(held.member(), "worker-0", "cursor starts at worker-0");

    // Walk the cursor back around to worker-0, releasing each lease so only
    // worker-0 is left carrying load.
    for expected in ["worker-1", "worker-2"] {
        let transient = lease(pool.try_admit(&request(16_000)).await.expect("admission"));
        assert_eq!(transient.member(), expected);
        drop(transient);
    }

    // Rotation now favours worker-0 and load does not.
    let selected = lease(pool.try_admit(&request(16_000)).await.expect("admission"));
    assert_ne!(
        selected.member(),
        "worker-0",
        "an idle member must win over one already serving a request"
    );
    drop(held);
}

#[tokio::test]
async fn select_member_for_lease_balances_and_respects_session_caps_and_busy_members() {
    use super::LocalProbeMode;
    use std::collections::BTreeMap;

    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    for server in &servers {
        mount_available(server, 1_000).await;
    }
    let mut config = worker_pool(&servers);
    for member in &mut config.members {
        member.max_active_sessions = 2;
    }
    let pool = LlamaCppPool::new(&config, &EmptyEnvironment).expect("pool");

    // worker-0 has 2 active sessions (at cap -> skipped), worker-1 has 1, worker-2 has 0.
    let sessions = BTreeMap::from([("worker-0".to_string(), 2), ("worker-1".to_string(), 1)]);
    let (selected, _, max_sessions) = pool
        .select_member_for_lease(&sessions)
        .await
        .expect("worker-2 must be selected");
    assert_eq!(selected, "worker-2");
    assert_eq!(max_sessions, 2);

    // Even when cursor would favour worker-0 (at 1 < 2), worker-1 (0 active sessions) wins.
    let sessions = BTreeMap::from([("worker-0".to_string(), 1), ("worker-2".to_string(), 1)]);
    let (selected, _, _) = pool
        .select_member_for_lease(&sessions)
        .await
        .expect("worker-1 has fewest sessions");
    assert_eq!(selected, "worker-1");

    // When every member is at its session cap, no member may be selected.
    let full = BTreeMap::from([
        ("worker-0".to_string(), 2),
        ("worker-1".to_string(), 2),
        ("worker-2".to_string(), 2),
    ]);
    assert_eq!(pool.select_member_for_lease(&full).await, None);

    // Busy members remain eligible for lane leases (`MemberState::Busy`).
    let busy_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"busy": true})))
        .mount(&busy_server)
        .await;
    let mut busy_cfg = super::local_pool_tests::example().local_pools["workers"].clone();
    busy_cfg.probe_mode = LocalProbeMode::Strata;
    busy_cfg.context_admission = super::ContextAdmissionMode::Skip;
    busy_cfg.status_path = None;
    busy_cfg.members.truncate(1);
    busy_cfg.members[0].base_url = reqwest::Url::parse(&busy_server.uri()).expect("mock URL");
    let busy_pool = LlamaCppPool::new(&busy_cfg, &EmptyEnvironment).expect("busy pool");
    let (busy_selected, _, _) = busy_pool
        .select_member_for_lease(&BTreeMap::new())
        .await
        .expect("busy member is still lease-eligible");
    assert_eq!(busy_selected, "worker-0");
}

#[tokio::test]
async fn try_admit_with_options_respects_active_member_sessions_cap_and_tiebreak() {
    use super::local_pool::LocalAdmitOptions;
    use std::collections::BTreeMap;

    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    for server in &servers {
        mount_available(server, 1_000).await;
    }
    let mut config = worker_pool(&servers);
    for member in &mut config.members {
        member.max_active_sessions = 2;
    }
    let pool = LlamaCppPool::new(&config, &EmptyEnvironment).expect("pool");

    // worker-0 is at cap (2 >= 2), worker-1 has 1 (< 2), worker-2 has 0 -> worker-2 wins tiebreak.
    let sessions = BTreeMap::from([("worker-0".to_string(), 2), ("worker-1".to_string(), 1)]);
    let admitted = lease(
        pool.try_admit_with_options(
            &request(1_024),
            LocalAdmitOptions {
                active_member_sessions: Some(&sessions),
                ..LocalAdmitOptions::default()
            },
        )
        .await
        .expect("admission"),
    );
    assert_eq!(admitted.member(), "worker-2");
    assert_eq!(admitted.member_max_active_sessions(), 2);
    drop(admitted);

    // When all members are at cap, admission fails as Busy.
    let full = BTreeMap::from([
        ("worker-0".to_string(), 2),
        ("worker-1".to_string(), 2),
        ("worker-2".to_string(), 2),
    ]);
    let busy = pool
        .try_admit_with_options(
            &request(1_024),
            LocalAdmitOptions {
                active_member_sessions: Some(&full),
                ..LocalAdmitOptions::default()
            },
        )
        .await
        .expect("busy outcome");
    assert_eq!(busy.state(), PoolAdmissionState::Busy);

    // Non-zero queue_timeout keeps in-flight-saturated members in the candidate set so queued
    // callers wait for a freed permit instead of failing fast before entering the semaphore queue.
    let queued_server = MockServer::start().await;
    mount_available(&queued_server, 1_000).await;
    let mut queued_cfg = super::local_pool_tests::example().local_pools["workers"].clone();
    queued_cfg.queue_timeout_ms = 500;
    queued_cfg.members.truncate(1);
    queued_cfg.members[0].base_url = reqwest::Url::parse(&queued_server.uri()).expect("mock URL");
    let queued_pool = LlamaCppPool::new(&queued_cfg, &EmptyEnvironment).expect("queued pool");
    let held_lease = lease(queued_pool.try_admit(&request(1_024)).await.expect("first"));
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(held_lease);
    });
    let waited = lease(
        queued_pool
            .try_admit(&request(1_024))
            .await
            .expect("queued second"),
    );
    assert_eq!(waited.member(), "worker-0");
    releaser.await.expect("join releaser");
}
