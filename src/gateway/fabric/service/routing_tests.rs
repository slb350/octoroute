//! Mutation discriminators for pinned-session routing, replica failover rebinding, and Turn-1 races.

use super::*;
use crate::gateway::fabric::{
    ContextAdmissionMode, LocalProbeMode, PinPolicy, ProviderRuntimeConfig,
    policy::RequestDirectives,
    state::{LeaseMode, NewLeaseRequest},
    time_util::now_epoch_secs,
};
use axum::http::{HeaderValue, header::AUTHORIZATION};
use secrecy::SecretString;
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

struct DualEnv;
impl Environment for DualEnv {
    fn get(&self, name: &str) -> Option<SecretString> {
        match name {
            "OCTOROUTE_API_KEY" => Some(SecretString::from("inbound-test-key".to_string())),
            "ZAI_API_KEY" => Some(SecretString::from("zai-key".to_string())),
            _ => None,
        }
    }
}

fn auth_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer inbound-test-key"),
    );
    headers
}

#[tokio::test]
async fn concurrent_turn_one_races_touch_guard_and_replica_rebind_are_exact() {
    let m0 = MockServer::start().await;
    let m1 = MockServer::start().await;
    let zai = MockServer::start().await;
    for srv in [&m1, &zai] {
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
            .mount(srv)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&m0)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "ok", "choices": []})))
        .mount(&m1)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "ok", "choices": []})))
        .mount(&zai)
        .await;

    let mut cfg = FabricConfig::from_toml(include_str!("../../../../config.toml")).expect("config");
    cfg.server.state_db = ":memory:".to_string();
    let workers = cfg.local_pools.get_mut("workers").expect("workers");
    workers.probe_mode = LocalProbeMode::Strata;
    workers.context_admission = ContextAdmissionMode::Skip;
    workers.status_path = None;
    workers.members.truncate(2);
    workers.members[0].base_url = reqwest::Url::parse(&m0.uri()).expect("m0");
    workers.members[1].base_url = reqwest::Url::parse(&m1.uri()).expect("m1");
    workers.members[1].resource_group = Some("supervisor-host".to_string());
    workers.members[1].max_active_sessions = 20;
    if let ProviderRuntimeConfig::Http { endpoint, .. } =
        &mut cfg.providers.get_mut("zai").expect("zai").runtime
    {
        *endpoint = reqwest::Url::parse(&zai.uri()).expect("zai");
    }
    cfg.routes.get_mut("worker").expect("worker").pin_policy = PinPolicy::SameModelReplica;
    let svc = FabricGatewayService::from_config(cfg, DualEnv).expect("svc");
    let runtime = svc.runtime();
    let now = now_epoch_secs();
    let ttl = i64::try_from(runtime.config.server.default_lease_ttl_s).unwrap_or(1_800);

    // 1. SameModelReplica failover from unhealthy worker-0 to healthy worker-1 rebinds member & resource_group.
    svc.store
        .try_acquire_lease(&NewLeaseRequest {
            lease_id: "rep-1".to_string(),
            client_name: "default".to_string(),
            route: "worker".to_string(),
            mode: LeaseMode::Proxy,
            target_kind: "pool".to_string(),
            target_name: "workers".to_string(),
            member_name: Some("worker-0".to_string()),
            resource_group: None,
            model: "coding-worker-model".to_string(),
            model_revision: Some("example-worker-revision".to_string()),
            protocol: Some("chat_completions".to_string()),
            privacy: "local_only".to_string(),
            job_id: None,
            now_secs: now,
            ttl_secs: ttl,
            target_max_sessions: 4,
            member_max_sessions: None,
            group_max_sessions: None,
        })
        .expect("rep-1");
    let mut rep_headers = auth_headers();
    rep_headers.insert("x-octoroute-session", HeaderValue::from_static("rep-1"));
    let worker_body =
        Bytes::from_static(br#"{"model":"worker","messages":[{"role":"user","content":"hi"}]}"#);
    let resp = svc.handle_chat(&rep_headers, worker_body.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    drop(resp);
    let rebound = svc.store.get_lease("rep-1").expect("get").expect("some");
    assert_eq!(rebound.member_name.as_deref(), Some("worker-1"));
    assert_eq!(rebound.resource_group.as_deref(), Some("supervisor-host"));

    // 2. Pinned turn touch guard: pass exact `now` directly so wall-clock ticks cannot short-circuit
    //    `lease.last_activity_at != now || lease.expires_at != next_expires_at`.
    let client = runtime
        .authenticator
        .authorize(&auth_headers(), false)
        .expect("client");
    let cloud_req = GatewayRequest::parse(
        br#"{"model":"cloud-sota","messages":[{"role":"user","content":"hi"}]}"#,
    )
    .expect("req");
    let cloud_plan = runtime
        .config
        .route_plan("cloud-sota", false)
        .expect("plan");
    for (id, created, lease_ttl) in [("touch-act", now - 5, ttl + 5), ("touch-exp", now, 60)] {
        let lease = svc
            .store
            .try_acquire_lease(&NewLeaseRequest {
                lease_id: id.to_string(),
                client_name: "default".to_string(),
                route: "cloud-sota".to_string(),
                mode: LeaseMode::Proxy,
                target_kind: "provider".to_string(),
                target_name: "zai".to_string(),
                member_name: None,
                resource_group: None,
                model: "glm-5.3".to_string(),
                model_revision: None,
                protocol: Some("open_ai".to_string()),
                privacy: "cloud_only".to_string(),
                job_id: None,
                now_secs: created,
                ttl_secs: lease_ttl,
                target_max_sessions: 10,
                member_max_sessions: None,
                group_max_sessions: None,
            })
            .expect("seed touch lease");
        let directives = RequestDirectives {
            session_id: Some(id.to_string()),
            ..Default::default()
        };
        let ctx = super::routing::DispatchContext {
            client: &client,
            directives: &directives,
            request_id: "req-touch",
            started_at: Instant::now(),
            skip_implicit_lease: false,
        };
        let r = svc
            .dispatch_pinned_lease(&runtime, &cloud_req, &cloud_plan, &lease, &ctx, now)
            .await;
        assert_eq!(r.status(), StatusCode::OK);
        drop(r);
        let updated = svc.store.get_lease(id).expect("get").expect("some");
        assert_eq!(updated.last_activity_at, now, "{id} last_activity_at");
        assert_eq!(updated.expires_at, now + ttl, "{id} expires_at");
    }

    // 3. Direct Turn-1 DuplicateLease races in local_step and provider_step.
    let worker_req = GatewayRequest::parse(&worker_body).expect("req");
    let worker_plan = runtime.config.route_plan("worker", true).expect("plan");
    for (id, kind, target, member, expect_status) in [
        (
            "lr-match",
            "pool",
            "workers",
            Some("worker-1"),
            StatusCode::OK,
        ),
        (
            "lr-kind",
            "provider",
            "workers",
            Some("worker-1"),
            StatusCode::CONFLICT,
        ),
        (
            "lr-pool",
            "pool",
            "other",
            Some("worker-1"),
            StatusCode::CONFLICT,
        ),
        (
            "lr-mem",
            "pool",
            "workers",
            Some("worker-0"),
            StatusCode::CONFLICT,
        ),
    ] {
        svc.store
            .try_acquire_lease(&NewLeaseRequest {
                lease_id: id.to_string(),
                client_name: "default".to_string(),
                route: "worker".to_string(),
                mode: LeaseMode::Proxy,
                target_kind: kind.to_string(),
                target_name: target.to_string(),
                member_name: member.map(str::to_string),
                resource_group: None,
                model: "coding-worker-model".to_string(),
                model_revision: None,
                protocol: None,
                privacy: "local_only".to_string(),
                job_id: None,
                now_secs: now,
                ttl_secs: 600,
                target_max_sessions: 20,
                member_max_sessions: None,
                group_max_sessions: None,
            })
            .expect("seed local race");
        let directives = RequestDirectives {
            session_id: Some(id.to_string()),
            ..Default::default()
        };
        let ctx = super::routing::DispatchContext {
            client: &client,
            directives: &directives,
            request_id: "req-1",
            started_at: Instant::now(),
            skip_implicit_lease: false,
        };
        let super::routing::StepOutcome::Committed(resp) = svc
            .local_step(
                &runtime,
                &worker_req,
                &worker_plan,
                "workers",
                false,
                &ctx,
                None,
                None,
                false,
            )
            .await
        else {
            panic!("expected committed response for {id}");
        };
        assert_eq!(resp.status(), expect_status, "local race {id}");
        drop(resp);
    }

    for (id, kind, target, expect_status) in [
        ("pr-match", "provider", "zai", StatusCode::OK),
        ("pr-kind", "pool", "zai", StatusCode::CONFLICT),
        ("pr-name", "provider", "kimi", StatusCode::CONFLICT),
    ] {
        svc.store
            .try_acquire_lease(&NewLeaseRequest {
                lease_id: id.to_string(),
                client_name: "default".to_string(),
                route: "cloud-sota".to_string(),
                mode: LeaseMode::Proxy,
                target_kind: kind.to_string(),
                target_name: target.to_string(),
                member_name: None,
                resource_group: None,
                model: "glm-5.3".to_string(),
                model_revision: None,
                protocol: None,
                privacy: "cloud_only".to_string(),
                job_id: None,
                now_secs: now,
                ttl_secs: 600,
                target_max_sessions: 20,
                member_max_sessions: None,
                group_max_sessions: None,
            })
            .expect("seed provider race");
        let directives = RequestDirectives {
            session_id: Some(id.to_string()),
            ..Default::default()
        };
        let ctx = super::routing::DispatchContext {
            client: &client,
            directives: &directives,
            request_id: "req-2",
            started_at: Instant::now(),
            skip_implicit_lease: false,
        };
        let super::routing::StepOutcome::Committed(resp) = svc
            .provider_step(
                &runtime,
                &cloud_req,
                &cloud_plan,
                "zai",
                false,
                &ctx,
                None,
                now,
            )
            .await
        else {
            panic!("expected committed response for {id}");
        };
        assert_eq!(resp.status(), expect_status, "provider race {id}");
        drop(resp);
    }
}
