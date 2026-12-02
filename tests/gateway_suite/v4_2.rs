//! End-to-end integration tests for Octoroute v4.2 features.

use super::v4_support::{EnvMap, send_json, v4_config};
use axum::http::{Method, StatusCode};
use octoroute::gateway::fabric::{FabricGatewayService, LocalCapability, fabric_gateway_app};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[tokio::test]
async fn anthropic_beta_forwards_on_local_and_cloud_native_messages_but_not_translated_chat() {
    let kimi_server = MockServer::start().await;
    let local_server = MockServer::start().await;
    let unused = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
        .mount(&local_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/status"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"busy": false})))
        .mount(&local_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_local",
            "type": "message",
            "role": "assistant",
            "model": "qwen3-coder",
            "content": [{"type": "text", "text": "local ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 4}
        })))
        .expect(1)
        .mount(&local_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_cloud",
            "type": "message",
            "role": "assistant",
            "model": "k3",
            "content": [{"type": "text", "text": "cloud ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 5, "output_tokens": 6}
        })))
        .expect(2)
        .mount(&kimi_server)
        .await;

    let mut cfg = v4_config(
        &kimi_server.uri(),
        &unused.uri(),
        &local_server.uri(),
        &unused.uri(),
    );
    cfg.local_pools
        .get_mut("strata-pool")
        .expect("strata-pool")
        .capabilities
        .insert(LocalCapability::Messages);

    let service = FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("service");
    let app = fabric_gateway_app(service);

    // 1. Local pool native /v1/messages forwards anthropic-beta.
    let (status, body, _) = send_json(
        &app,
        Method::POST,
        "/v1/messages",
        "worker-secret",
        &[("anthropic-beta", "interleaved-thinking-2025-05-14")],
        Some(json!({
            "model": "strata-local",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "hi"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "local /v1/messages body={body}");

    // 2. Cloud native /v1/messages forwards anthropic-beta.
    let (status, body, _) = send_json(
        &app,
        Method::POST,
        "/v1/messages",
        "worker-secret",
        &[("anthropic-beta", "token-counting-2024-11-01")],
        Some(json!({
            "model": "anthropic-direct",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "hi"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "cloud /v1/messages body={body}");

    // 3. ChatCompletions -> AnthropicTranslate MUST NOT forward anthropic-beta.
    let (status, body, _) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("anthropic-beta", "should-not-forward")],
        Some(json!({
            "model": "anthropic-direct",
            "messages": [{"role": "user", "content": "hi"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "translated chat body={body}");

    let local_reqs = local_server.received_requests().await.expect("local reqs");
    let local_msg = local_reqs
        .iter()
        .find(|r| r.url.path() == "/v1/messages")
        .expect("local /v1/messages request");
    assert_eq!(
        local_msg
            .headers
            .get("anthropic-beta")
            .and_then(|v| v.to_str().ok()),
        Some("interleaved-thinking-2025-05-14")
    );

    let kimi_reqs = kimi_server.received_requests().await.expect("kimi reqs");
    assert_eq!(kimi_reqs.len(), 2);
    assert_eq!(
        kimi_reqs[0]
            .headers
            .get("anthropic-beta")
            .and_then(|v| v.to_str().ok()),
        Some("token-counting-2024-11-01")
    );
    assert!(!kimi_reqs[1].headers.contains_key("anthropic-beta"));
}

#[tokio::test]
async fn per_member_max_active_sessions_spreads_strict_sessions_and_rejects_third() {
    let m0 = MockServer::start().await;
    let m1 = MockServer::start().await;
    for server in [&m0, &m1] {
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"busy": false})))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "ok",
                "model": "qwen3-coder",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5}
            })))
            .mount(server)
            .await;
    }

    let mut cfg = v4_config(&m0.uri(), &m0.uri(), &m0.uri(), &m0.uri());
    let pool = cfg.local_pools.get_mut("strata-pool").expect("strata-pool");
    pool.members[0].name = "worker-0".to_string();
    pool.members[0].resource_group = None;
    pool.members[0].max_active_sessions = 1;
    let mut second = pool.members[0].clone();
    second.name = "worker-1".to_string();
    second.base_url = reqwest::Url::parse(&format!("{}/", m1.uri())).expect("m1 url");
    second.max_active_sessions = 2;
    pool.members.push(second);

    let app = fabric_gateway_app(
        FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("service"),
    );

    // Session 1 completes Turn 1 (in_flight returns to 0); Session 2 spreads to worker-1.
    let (s1, _, h1) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("x-octoroute-session", "sess-a")],
        Some(json!({"model": "strata-local", "messages": [{"role": "user", "content": "1"}]})),
    )
    .await;
    assert_eq!(s1, StatusCode::OK);
    let member1 = h1["x-octoroute-member"]
        .to_str()
        .expect("member1")
        .to_string();
    assert_eq!(member1, "worker-0");

    let (s2, _, h2) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("x-octoroute-session", "sess-b")],
        Some(json!({"model": "strata-local", "messages": [{"role": "user", "content": "2"}]})),
    )
    .await;
    assert_eq!(s2, StatusCode::OK);
    let member2 = h2["x-octoroute-member"]
        .to_str()
        .expect("member2")
        .to_string();
    assert_eq!(member2, "worker-1");

    // Session 3 arrives with cursor rotated back to worker-0 (which is at 1/1 sessions).
    // It MUST skip worker-0 and land on worker-1 (1/2 -> 2/2).
    let (s3, b3, h3) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("x-octoroute-session", "sess-c")],
        Some(json!({"model": "strata-local", "messages": [{"role": "user", "content": "3"}]})),
    )
    .await;
    assert_eq!(s3, StatusCode::OK, "3rd session body={b3}");
    assert_eq!(h3["x-octoroute-member"], "worker-1");

    // 4th concurrent session must be rejected with local_busy (both members full: 1/1 + 2/2).
    let (s4, b4, _) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("x-octoroute-session", "sess-d")],
        Some(json!({"model": "strata-local", "messages": [{"role": "user", "content": "4"}]})),
    )
    .await;
    assert_eq!(s4, StatusCode::SERVICE_UNAVAILABLE, "4th session body={b4}");
    assert_eq!(b4["error"]["code"], "local_busy");

    // A stateless request (no session header) still succeeds when in_flight == 0, even though
    // every member's session-pinning cap is full.
    let (stateless_s, stateless_b, _) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[],
        Some(json!({"model": "strata-local", "messages": [{"role": "user", "content": "stateless"}]})),
    )
    .await;
    assert_eq!(stateless_s, StatusCode::OK, "stateless body={stateless_b}");

    // Release sess-b (worker-1 drops to 1/2), then acquire an explicit lease: it must pick worker-1,
    // never worker-0 (still 1/1).
    let (rel_s, _, _) = send_json(
        &app,
        Method::DELETE,
        "/v1/leases/sess-b",
        "orch-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(rel_s, StatusCode::OK);
    let (s5, b5, _) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({"route": "strata-local", "lease_id": "sess-e"})),
    )
    .await;
    assert_eq!(s5, StatusCode::CREATED, "explicit lease body={b5}");
    assert_eq!(b5["member"], "worker-1");

    // Explicit POST /v1/leases also rejects a 4th session with no_eligible_lease_target.
    let (s6, b6, _) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({"route": "strata-local", "lease_id": "sess-f"})),
    )
    .await;
    assert_eq!(s6, StatusCode::SERVICE_UNAVAILABLE, "full lease body={b6}");
    assert_eq!(b6["error"]["code"], "no_eligible_lease_target");
}

#[tokio::test]
async fn lease_acquire_filters_by_protocol_and_mode_before_budget_checks() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/status"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"busy": false})))
        .mount(&mock)
        .await;

    let mut cfg = v4_config(&mock.uri(), &mock.uri(), &mock.uri(), &mock.uri());
    // Route with zai (capped open_ai), strata-pool (chat only unless Messages enabled), kimi (anthropic), codex-native (external_managed).
    cfg.routes.insert(
        "mixed-lease".to_string(),
        octoroute::gateway::fabric::VirtualRoute {
            model: "mixed-lease".to_string(),
            privacy: octoroute::gateway::fabric::RoutePrivacy::CloudAllowed,
            pin_policy: octoroute::gateway::fabric::PinPolicy::Strict,
            default_reasoning_effort: octoroute::gateway::fabric::ReasoningEffort::Medium,
            priority: octoroute::gateway::fabric::RoutePriority::Normal,
            queue_timeout_ms: None,
            require_lease: false,
            fallback_on: std::collections::BTreeSet::new(),
            tiers: vec![octoroute::gateway::fabric::RouteTier {
                strategy: octoroute::gateway::fabric::TierStrategy::Ordered,
                targets: vec![
                    octoroute::gateway::fabric::RouteTarget::Provider("zai".to_string()),
                    octoroute::gateway::fabric::RouteTarget::LocalPool("strata-pool".to_string()),
                    octoroute::gateway::fabric::RouteTarget::Provider("kimi".to_string()),
                    octoroute::gateway::fabric::RouteTarget::Provider("codex-native".to_string()),
                ],
            }],
        },
    );

    let app = fabric_gateway_app(
        FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("service"),
    );

    // Cap `zai` (open_ai) via drain override so any accidental budget check on `zai` would set saw_budget_or_cooldown.
    let (ov_s, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/zai/override",
        "admin-secret",
        &[],
        Some(json!({"drained": true, "ttl_s": 300})),
    )
    .await;
    assert_eq!(ov_s, StatusCode::OK);

    // 1. mode=native + protocol=... -> 400 invalid_lease_mode.
    let (s, b, _) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({"route": "mixed-lease", "mode": "native", "protocol": "chat_completions"})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "body={b}");
    assert_eq!(b["error"]["code"], "invalid_lease_mode");

    // 2. protocol=anthropic_messages skips zai (open_ai) & strata-pool (chat only) -> picks kimi.
    let (s, b, _) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({"route": "mixed-lease", "protocol": "anthropic_messages", "lease_id": "ls-anth"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "body={b}");
    assert_eq!(b["target"], "provider:kimi");

    // 3. mode=native skips zai, strata-pool, kimi -> picks codex-native without hitting zai's drain override.
    let (s, b, _) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({"route": "mixed-lease", "mode": "native", "lease_id": "ls-nat"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "body={b}");
    assert_eq!(b["target"], "provider:codex-native");
    assert_eq!(b["mode"], "native");

    // 4. protocol=open_ai_responses finds no compatible target -> 503 no_eligible_lease_target (NOT 429 from drained zai!).
    let (s, b, _) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({"route": "mixed-lease", "protocol": "open_ai_responses"})),
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "body={b}");
    assert_eq!(b["error"]["code"], "no_eligible_lease_target");

    // 5. mode=proxy on hybrid-factory skips codex-native (external_managed) and picks kimi.
    let (s, b, _) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({"route": "hybrid-factory", "mode": "proxy", "lease_id": "ls-proxy"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "body={b}");
    assert_eq!(b["target"], "provider:kimi");

    // 6. Local pool with LocalCapability::Messages admits protocol=anthropic_messages and records it.
    let mut cfg_msg = v4_config(&mock.uri(), &mock.uri(), &mock.uri(), &mock.uri());
    cfg_msg
        .local_pools
        .get_mut("strata-pool")
        .expect("strata-pool")
        .capabilities
        .insert(LocalCapability::Messages);
    let app_msg = fabric_gateway_app(
        FabricGatewayService::from_config(cfg_msg, EnvMap::standard()).expect("service"),
    );
    let (s, b, _) = send_json(
        &app_msg,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({"route": "strata-local", "protocol": "anthropic_messages", "lease_id": "ls-local-anth"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "local messages lease body={b}");
    assert_eq!(b["target"], "pool:strata-pool");
    assert_eq!(b["protocol"], "anthropic_messages");
}
