//! Mutation discriminators for local-pool admission and lease safety.

use super::*;
use crate::gateway::fabric::local_pool_tests::{
    EmptyEnvironment, example as config, mount_available, mount_probes_ready, single_member_pool,
    worker_pool,
};
use crate::gateway::fabric::queue::RoutePriority;
use crate::gateway::request::GatewayRequest;
use secrecy::SecretString;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

fn request(output_tokens: u32) -> GatewayRequest {
    GatewayRequest::parse(
        &serde_json::to_vec(&json!({
            "model": "worker",
            "messages": [{"role": "user", "content": "bounded request"}],
            "max_completion_tokens": output_tokens
        }))
        .expect("request JSON"),
    )
    .expect("gateway request")
}

#[tokio::test]
async fn round_robin_cursor_wraps_before_rotation_continues() {
    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    for server in &servers {
        mount_available(server, 1).await;
    }
    let pool = LlamaCppPool::new(&worker_pool(&servers), &EmptyEnvironment).expect("pool");

    for expected in ["worker-0", "worker-1", "worker-2", "worker-0"] {
        let outcome = pool.try_admit(&request(1_024)).await.expect("admission");
        let PoolAdmissionOutcome::Admitted(lease) = outcome else {
            panic!("member {expected} must admit")
        };
        assert_eq!(lease.member(), expected);
        assert_eq!(lease.pool(), "workers");
        assert_eq!(lease.model_revision(), "example-worker-revision");
        assert_eq!(lease.chat_url().path(), "/v1/chat/completions");
        drop(lease);
    }

    assert_eq!(
        pool.inner.cursor.load(Ordering::Relaxed),
        1,
        "the cursor must stay bounded after wrapping past the last member"
    );
}

#[tokio::test]
async fn pool_lease_debug_names_safe_routing_fields_and_redacts_sensitive_fields() {
    let pool_config = config().local_pools["workers"].clone();
    let pool = LlamaCppPool::new(&pool_config, &EmptyEnvironment).expect("pool");
    let permits = pool.inner.members[0]
        .acquire_permits(RoutePriority::Normal, Duration::ZERO)
        .await
        .expect("permit");
    let lease = PoolLease {
        pool: "workers".to_string(),
        member: "worker-0".to_string(),
        resource_group: None,
        model: "coding-worker-model".to_string(),
        model_revision: "revision-safe".to_string(),
        client: reqwest::Client::new(),
        chat_url: Url::parse("http://127.0.0.1/v1/chat/completions").expect("URL"),
        api_key: Some(SecretString::from("member-secret".to_string())),
        request_body: Bytes::from_static(b"prompt-secret"),
        protocol: crate::gateway::request::InboundProtocol::ChatCompletions,
        anthropic_beta: None,
        member_max_active_sessions: 1,
        deadlines: UpstreamDeadlines::new(1_000, None),
        permits,
    };

    let debug = format!("{lease:?}");

    for visible in ["PoolLease", "workers", "worker-0", "revision-safe"] {
        assert!(
            debug.contains(visible),
            "missing safe field `{visible}`: {debug}"
        );
    }
    assert_eq!(debug.matches("[REDACTED]").count(), 2, "{debug}");
    for secret in ["member-secret", "prompt-secret"] {
        assert!(!debug.contains(secret), "debug leaked `{secret}`: {debug}");
    }
}

#[tokio::test]
async fn exact_total_context_use_is_admitted() {
    let server = MockServer::start().await;
    mount_probes_ready(&server).await;

    let output_tokens = 1_024;
    let pool_config = single_member_pool(&server);
    let input_tokens =
        pool_config.context_window - pool_config.context_safety_tokens - output_tokens;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions/input_tokens"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"input_tokens": input_tokens})),
        )
        .mount(&server)
        .await;
    let pool = LlamaCppPool::new(&pool_config, &EmptyEnvironment).expect("pool");

    let outcome = pool
        .try_admit(&request(output_tokens))
        .await
        .expect("admission");

    assert_eq!(outcome.state(), PoolAdmissionState::Ready);
}

#[test]
fn readiness_token_probe_body_is_the_fixed_minimal_chat() {
    let pool_config = config().local_pools["workers"].clone();
    let pool = LlamaCppPool::new(&pool_config, &EmptyEnvironment).expect("pool");

    let body: Value = serde_json::from_slice(&pool.token_count_probe_body()).expect("probe JSON");

    assert_eq!(
        body,
        json!({
            "model": "coding-worker-model",
            "messages": [{"role": "user", "content": "ping"}]
        })
    );
}

#[tokio::test]
async fn fully_reserved_members_are_not_admission_candidates() {
    let pool_config = config().local_pools["workers"].clone();
    let pool = LlamaCppPool::new(&pool_config, &EmptyEnvironment).expect("pool");
    let mut reserved = Vec::new();
    for _ in 0..pool.inner.members[0].max_in_flight {
        reserved.push(
            pool.inner.members[0]
                .permits
                .try_acquire()
                .expect("reserve member"),
        );
    }

    let candidates = pool.candidates();

    assert_eq!(candidates.len(), pool.inner.members.len() - 1);
    assert!(candidates.iter().all(|candidate| candidate.index != 0));
    drop(reserved);
}

#[tokio::test]
async fn pool_tracks_in_flight_resource_group_availability_and_warm_model_affinity() {
    use crate::gateway::fabric::{ResourceGroupConfig, resource_group::ResourceGroupRegistry};
    use std::collections::BTreeMap;

    let mut groups_cfg = BTreeMap::new();
    groups_cfg.insert(
        "gpu-0".to_string(),
        ResourceGroupConfig {
            name: "gpu-0".to_string(),
            max_in_flight: 1,
            max_active_sessions: Some(2),
            max_queue_depth: 0,
            prefer_loaded_model: true,
        },
    );
    groups_cfg.insert(
        "gpu-1".to_string(),
        ResourceGroupConfig {
            name: "gpu-1".to_string(),
            max_in_flight: 1,
            max_active_sessions: Some(2),
            max_queue_depth: 0,
            prefer_loaded_model: true,
        },
    );
    let groups = ResourceGroupRegistry::new(&groups_cfg);

    let mut pool_config = config().local_pools["workers"].clone();
    pool_config.members.truncate(2);
    pool_config.members[0].resource_group = Some("gpu-0".to_string());
    pool_config.members[1].resource_group = Some("gpu-1".to_string());

    let pool = LlamaCppPool::with_client_and_groups(
        &pool_config,
        &EmptyEnvironment,
        reqwest::Client::new(),
        &groups,
    )
    .expect("pool");

    // In-flight tracks sum across all members.
    assert_eq!(pool.in_flight(), 0);
    let p0 = pool.inner.members[0].permits.try_acquire().expect("m0");
    assert_eq!(pool.in_flight(), 1);
    let p1 = pool.inner.members[1].permits.try_acquire().expect("m1");
    assert_eq!(pool.in_flight(), 2);
    drop(p0);
    drop(p1);
    assert_eq!(pool.in_flight(), 0);

    // Exhausting gpu-0 hides member 0 from immediately available candidates.
    let g0 = groups.get("gpu-0").expect("gpu-0");
    let g_permit = g0.try_acquire().expect("gpu-0 permit");
    assert!(!pool.inner.members[0].immediately_available());
    assert!(pool.inner.members[1].immediately_available());
    drop(g_permit);
    assert!(pool.inner.members[0].immediately_available());

    // Warm loaded model on gpu-1 ranks member 1 ahead of cold member 0.
    let g1 = groups.get("gpu-1").expect("gpu-1");
    g1.mark_loaded_model(&pool_config.model);
    assert!(!pool.inner.members[0].has_loaded_model(&pool_config.model));
    assert!(pool.inner.members[1].has_loaded_model(&pool_config.model));
    assert_eq!(pool.candidates_with_busy()[0].member.name, "worker-1");
}

#[tokio::test]
async fn select_member_for_lease_rotates_and_respects_enabled_and_pinned_options() {
    use crate::gateway::fabric::{
        ContextAdmissionMode, LocalProbeMode, ResourceGroupConfig,
        resource_group::ResourceGroupRegistry,
    };
    use std::collections::BTreeMap;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    for server in &servers {
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
            .mount(server)
            .await;
    }

    let mut groups_cfg = BTreeMap::new();
    groups_cfg.insert(
        "gpu-a".to_string(),
        ResourceGroupConfig {
            name: "gpu-a".to_string(),
            max_in_flight: 1,
            max_active_sessions: Some(2),
            max_queue_depth: 0,
            prefer_loaded_model: true,
        },
    );
    let groups = ResourceGroupRegistry::new(&groups_cfg);

    let mut pool_config = config().local_pools["workers"].clone();
    pool_config.probe_mode = LocalProbeMode::Strata;
    pool_config.context_admission = ContextAdmissionMode::Skip;
    pool_config.status_path = None;
    for (idx, member) in pool_config.members.iter_mut().enumerate() {
        member.base_url = reqwest::Url::parse(&servers[idx].uri()).expect("url");
        member.max_active_sessions = idx + 2;
        member.resource_group = if idx == 0 {
            Some("gpu-a".to_string())
        } else {
            None
        };
    }

    let mut disabled_cfg = pool_config.clone();
    disabled_cfg.enabled = false;
    let disabled_pool = LlamaCppPool::new(&disabled_cfg, &EmptyEnvironment).expect("disabled");
    assert_eq!(
        disabled_pool
            .select_member_for_lease(&BTreeMap::new())
            .await,
        None
    );

    let pool = LlamaCppPool::with_client_and_groups(
        &pool_config,
        &EmptyEnvironment,
        reqwest::Client::new(),
        &groups,
    )
    .expect("pool");
    let empty_sessions = BTreeMap::new();
    let picks = [
        pool.select_member_for_lease(&empty_sessions).await,
        pool.select_member_for_lease(&empty_sessions).await,
        pool.select_member_for_lease(&empty_sessions).await,
        pool.select_member_for_lease(&empty_sessions).await,
    ];
    assert_eq!(
        picks,
        [
            Some(("worker-0".to_string(), Some("gpu-a".to_string()), 2)),
            Some(("worker-1".to_string(), None, 3)),
            Some(("worker-2".to_string(), None, 4)),
            Some(("worker-0".to_string(), Some("gpu-a".to_string()), 2)),
        ]
    );
    assert_eq!(
        pool.inner.cursor.load(Ordering::Relaxed),
        1,
        "cursor must wrap modulo member count rather than grow unbounded"
    );

    // Pinned member selection (strict and replica-failover) prefers the pinned replica.
    let req = request(100);
    let strict0 = pool
        .try_admit_with_options(
            &req,
            LocalAdmitOptions {
                pinned_member: Some("worker-0"),
                allow_replica_failover: false,
                ..LocalAdmitOptions::default()
            },
        )
        .await
        .expect("strict pinned 0")
        .into_lease()
        .expect("lease 0");
    assert_eq!(strict0.member(), "worker-0");
    assert_eq!(strict0.resource_group(), Some("gpu-a"));
    assert_eq!(strict0.model(), "coding-worker-model");
    drop(strict0);

    let strict = pool
        .try_admit_with_options(
            &req,
            LocalAdmitOptions {
                pinned_member: Some("worker-1"),
                allow_replica_failover: false,
                ..LocalAdmitOptions::default()
            },
        )
        .await
        .expect("strict pinned")
        .into_lease()
        .expect("lease");
    assert_eq!(strict.member(), "worker-1");
    assert_eq!(strict.resource_group(), None);
    drop(strict);

    let failover = pool
        .try_admit_with_options(
            &req,
            LocalAdmitOptions {
                pinned_member: Some("worker-2"),
                allow_replica_failover: true,
                ..LocalAdmitOptions::default()
            },
        )
        .await
        .expect("replica failover");
    assert_eq!(failover.into_lease().expect("lease").member(), "worker-2");
}

#[tokio::test]
async fn strata_health_and_status_probes_classify_busy_unhealthy_and_cache_404() {
    use crate::gateway::fabric::{ContextAdmissionMode, LocalProbeMode};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    async fn build_member(
        uri: &str,
        probe_mode: LocalProbeMode,
        status_path: Option<&str>,
    ) -> LlamaCppPool {
        let mut pool_config = config().local_pools["workers"].clone();
        pool_config.probe_mode = probe_mode;
        pool_config.context_admission = if probe_mode == LocalProbeMode::LlamaCpp {
            ContextAdmissionMode::Exact
        } else {
            ContextAdmissionMode::Skip
        };
        pool_config.status_path = status_path.map(str::to_string);
        pool_config.members.truncate(1);
        pool_config.members[0].base_url = reqwest::Url::parse(uri).expect("url");
        LlamaCppPool::new(&pool_config, &EmptyEnvironment).expect("pool")
    }

    // Strata /health 200 JSON busy fields and HTTP 503 vs 500 vs LlamaCpp 503.
    for (body, expected) in [
        (json!({"busy": true}), MemberState::Busy),
        (json!({"queue_full": true}), MemberState::Busy),
        (json!({"status": "busy"}), MemberState::Busy),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .mount(&server)
            .await;
        let pool = build_member(&server.uri(), LocalProbeMode::Strata, None).await;
        assert_eq!(
            pool.inner.members[0].availability_state().await,
            expected,
            "health payload {body}"
        );
    }

    for (mode, status, expected) in [
        (LocalProbeMode::Strata, 503, MemberState::Busy),
        (LocalProbeMode::Strata, 500, MemberState::Unhealthy),
        (LocalProbeMode::LlamaCpp, 503, MemberState::Unhealthy),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let pool = build_member(&server.uri(), mode, None).await;
        assert_eq!(
            pool.inner.members[0].availability_state().await,
            expected,
            "{mode:?} status {status}"
        );
    }

    // Strata /v1/status 404 is negatively cached (only 1 GET across 2 probes).
    let absent_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
        .mount(&absent_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/status"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&absent_server)
        .await;
    let pool = build_member(
        &absent_server.uri(),
        LocalProbeMode::Strata,
        Some("v1/status"),
    )
    .await;
    assert_eq!(
        pool.inner.members[0].availability_state().await,
        MemberState::Ready
    );
    assert_eq!(
        pool.inner.members[0].availability_state().await,
        MemberState::Ready
    );

    // Strata /v1/status 200 JSON busy fields.
    for body in [
        json!({"busy": true}),
        json!({"queue_full": true}),
        json!({"status": "busy"}),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .mount(&server)
            .await;
        let pool = build_member(&server.uri(), LocalProbeMode::Strata, Some("v1/status")).await;
        assert_eq!(
            pool.inner.members[0].availability_state().await,
            MemberState::Busy,
            "status payload {body}"
        );
    }
}

#[tokio::test]
async fn ranked_candidates_distinguishes_lease_order_vs_dispatch_order_and_disabled_lease_selection()
 {
    let mut pool_config = config().local_pools["workers"].clone();
    pool_config.members.truncate(2);
    for member in &mut pool_config.members {
        member.max_in_flight = 4;
        member.max_active_sessions = 4;
    }

    let mut disabled_cfg = pool_config.clone();
    disabled_cfg.enabled = false;
    let disabled_pool = LlamaCppPool::new(&disabled_cfg, &EmptyEnvironment).expect("disabled");
    assert_eq!(
        disabled_pool
            .select_member_for_lease(&BTreeMap::new())
            .await,
        None
    );

    let pool = LlamaCppPool::new(&pool_config, &EmptyEnvironment).expect("pool");
    // worker-0: active_sessions = 0, in_flight = 1
    // worker-1: active_sessions = 1, in_flight = 0
    let _held = pool.inner.members[0]
        .permits
        .try_acquire()
        .expect("hold one in-flight permit on worker-0");
    let sessions = BTreeMap::from([("worker-1".to_string(), 1)]);

    let lease_ranked = pool.ranked_candidates(Some(&sessions), true, true);
    assert_eq!(
        lease_ranked[0].member.name, "worker-0",
        "lease_order=true must prefer active_sessions=0, in_flight=1 over active_sessions=1, in_flight=0"
    );

    let dispatch_ranked = pool.ranked_candidates(Some(&sessions), false, true);
    assert_eq!(
        dispatch_ranked[0].member.name, "worker-1",
        "lease_order=false must prefer in_flight=0, active_sessions=1 over in_flight=1, active_sessions=0"
    );
}
