//! End-to-end v4 data-plane contracts: native `/v1/messages` & `/v1/responses` passthrough,
//! Strata/oMLX pools & shared hardware resource groups, implicit `X-Octoroute-Session` pinning,
//! and headroom-driven tiered routing.

mod v4_support;

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use octoroute::gateway::fabric::{FabricGatewayService, fabric_gateway_app};
use serde_json::json;
use tower::ServiceExt;
use v4_support::{EnvMap, send_json, v4_config};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, header, method, path},
};

#[tokio::test]
async fn native_messages_and_responses_passthrough_preserve_payload_and_tap_usage() {
    let kimi = MockServer::start().await;
    let openai = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/messages"))
        .and(header("x-api-key", "kimi-upstream-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .and(body_json(json!({
            "model": "k3",
            "max_tokens": 16384,
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": "hello"}],
            "thinking": {"type": "enabled", "budget_tokens": 2048}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "k3",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {
                "input_tokens": 400,
                "output_tokens": 80,
                "cache_read_input_tokens": 250,
                "cache_creation_input_tokens": 50
            }
        })))
        .expect(1)
        .mount(&kimi)
        .await;

    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer openai-upstream-key"))
        .and(body_json(json!({
            "model": "gpt-5.6-sol",
            "input": "check diff",
            "reasoning": {"effort": "high"}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp_1",
            "status": "completed",
            "usage": {
                "input_tokens": 120,
                "output_tokens": 35,
                "input_tokens_details": {"cached_tokens": 60}
            }
        })))
        .expect(1)
        .mount(&openai)
        .await;

    let cfg = v4_config(&kimi.uri(), &kimi.uri(), &kimi.uri(), &openai.uri());
    let app = fabric_gateway_app(
        FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("svc"),
    );

    // Authenticate `/v1/messages` using Anthropic-native `x-api-key` header!
    let msg_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header("x-api-key", "worker-secret")
        .header("x-octoroute-job", "job-msg")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "model": "anthropic-direct",
                "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
                "messages": [{"role": "user", "content": "hello"}],
                "thinking": {"type": "enabled", "budget_tokens": 2048}
            }))
            .expect("json"),
        ))
        .expect("req");
    let resp = app.clone().oneshot(msg_req).await.expect("resp");
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("drain");

    // Native `/v1/responses` passthrough.
    let (status, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/responses",
        "worker-secret",
        &[("x-octoroute-job", "job-resp")],
        Some(json!({
            "model": "responses-direct",
            "input": "check diff",
            "reasoning": {"effort": "high"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Passive usage ledger recorded both turns with cache counts!
    let (status, usage, _) = send_json(
        &app,
        Method::GET,
        "/v1/usage?job_id=job-msg",
        "orch-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(usage["totals"]["requests"], 1);
    assert_eq!(usage["totals"]["input_tokens"], 400);
    assert_eq!(usage["totals"]["output_tokens"], 80);
    assert_eq!(usage["totals"]["cache_read_tokens"], 250);
    assert_eq!(usage["totals"]["cache_write_tokens"], 50);

    let (status, usage, _) = send_json(
        &app,
        Method::GET,
        "/v1/usage?job_id=job-resp",
        "orch-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(usage["totals"]["input_tokens"], 120);
    assert_eq!(usage["totals"]["output_tokens"], 35);
    assert_eq!(usage["totals"]["cache_read_tokens"], 60);
}

#[tokio::test]
async fn strata_local_pool_admits_without_llama_cpp_slots_or_input_tokens_and_tracks_resource_group()
 {
    let strata = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "healthy"})))
        .mount(&strata)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/status"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"busy": false})))
        .mount(&strata)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "local-1",
            "model": "qwen3-coder",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 55, "completion_tokens": 12}
        })))
        .expect(1)
        .mount(&strata)
        .await;

    let cfg = v4_config(&strata.uri(), &strata.uri(), &strata.uri(), &strata.uri());
    let app = fabric_gateway_app(
        FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("svc"),
    );

    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("x-octoroute-privacy", "local-only")],
        Some(json!({"model": "strata-local", "messages": [{"role": "user", "content": "hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-pool"], "strata-pool");
    assert_eq!(headers["x-octoroute-member"], "studio-0");

    // Budget reflects the warm loaded model on the shared `studio` hardware group!
    let (status, budget, _) =
        send_json(&app, Method::GET, "/v1/budget", "orch-secret", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(budget["resource_groups"][0]["name"], "studio");
    assert_eq!(budget["resource_groups"][0]["loaded_model"], "qwen3-coder");
}

#[tokio::test]
async fn implicit_session_pins_on_turn_one_and_most_headroom_picks_least_consumed_provider() {
    let kimi = MockServer::start().await;
    let zai = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "from kimi"}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })))
        .mount(&kimi)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "z1",
            "model": "glm-5.3",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "from zai"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 20, "completion_tokens": 10}
        })))
        .mount(&zai)
        .await;

    let cfg = v4_config(&kimi.uri(), &zai.uri(), &zai.uri(), &zai.uri());
    let app = fabric_gateway_app(
        FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("svc"),
    );

    // Kimi has 15% headroom (50/65); Zai has 70% headroom (10/80) -> `most_headroom` picks Zai!
    let (status, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/kimi/quota",
        "orch-secret",
        &[],
        Some(json!({"windows": [{"name": "weekly", "used_pct": 50.0, "resets_at": "2099-12-06T00:00:00Z"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/zai/quota",
        "orch-secret",
        &[],
        Some(json!({"windows": [{"name": "weekly", "used_pct": 10.0, "resets_at": "2099-12-06T00:00:00Z"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Turn 1 with implicit `X-Octoroute-Session` pins to Zai.
    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("x-octoroute-session", "implicit-sess-1")],
        Some(
            json!({"model": "oxygen-worker", "messages": [{"role": "user", "content": "turn 1"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-provider"], "zai");
    assert_eq!(headers["x-octoroute-session"], "implicit-sess-1");

    // Flip headroom so Kimi now has much more headroom than Zai (10% vs 75% used).
    let (status, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/kimi/quota",
        "orch-secret",
        &[],
        Some(json!({"windows": [{"name": "weekly", "used_pct": 10.0, "resets_at": "2099-12-06T00:00:00Z"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/zai/quota",
        "orch-secret",
        &[],
        Some(json!({"windows": [{"name": "weekly", "used_pct": 75.0, "resets_at": "2099-12-06T00:00:00Z"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Turn 2 with the SAME session stays strictly pinned to Zai (never flips mid-session!).
    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("x-octoroute-session", "implicit-sess-1")],
        Some(
            json!({"model": "oxygen-worker", "messages": [{"role": "user", "content": "turn 2"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-provider"], "zai");

    // Meanwhile a brand-new stateless turn picks Kimi because Kimi now leads in headroom!
    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[],
        Some(json!({"model": "oxygen-worker", "messages": [{"role": "user", "content": "fresh"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-provider"], "kimi");
}

#[tokio::test]
async fn pinned_local_pool_policies_enforce_strict_replica_failover_and_context_escalation() {
    let m0 = MockServer::start().await;
    let m1 = MockServer::start().await;
    let cloud = MockServer::start().await;

    // m0 serves healthy initially, then m1 is always healthy with a larger/normal chat response.
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
        .mount(&m1)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m1-ok",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "from m1"}, "finish_reason": "stop"}]
        })))
        .mount(&m1)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "cloud-ok",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "from cloud"}, "finish_reason": "stop"}]
        })))
        .mount(&cloud)
        .await;

    // m0 fails health so replica failover must switch to m1 while strict fails closed.
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&m0)
        .await;

    let toml = format!(
        r#"
config_version = 4

[server]
host = "127.0.0.1"
port = 8081
state_db = ":memory:"

[[server.clients]]
name = "admin"
api_key_env = "ADMIN_KEY"
role = "admin"

[fabric]

[[fabric.resource_groups]]
name = "gpu-1"
max_in_flight = 2
max_active_sessions = 4

[[fabric.local_pools]]
name = "workers"
probe_mode = "strata"
context_admission = "skip"
model = "local-model"
model_revision = "rev-1"
context_window = 4096
context_safety_tokens = 256
default_max_output_tokens = 512
capabilities = ["chat", "stream"]

[[fabric.local_pools.members]]
name = "m0"
base_url = "{m0_uri}"
max_in_flight = 2
max_active_sessions = 2
priority = 10

[[fabric.local_pools.members]]
name = "m1"
base_url = "{m1_uri}"
resource_group = "gpu-1"
max_in_flight = 2
max_active_sessions = 2
priority = 20

[[fabric.providers]]
name = "zai"
kind = "http"
endpoint = "https://api.z.ai/api/coding/paas/v4"
protocol = "open_ai"
model = "glm-5.3"
api_key_env = "ZAI_API_KEY"
max_in_flight = 2
max_active_sessions = 4

[routing]
default_model = "strict-local"

[[routing.routes]]
model = "strict-local"
privacy = "cloud_allowed"
pin_policy = "strict"
fallback_on = ["busy", "unhealthy", "context_overflow", "precommit_failure"]
[[routing.routes.tiers]]
strategy = "ordered"
targets = ["pool:workers"]
[[routing.routes.tiers]]
strategy = "ordered"
targets = ["provider:zai"]

[[routing.routes]]
model = "replica-local"
privacy = "local_only"
pin_policy = "same_model_replica"
fallback_on = ["busy", "unhealthy"]
[[routing.routes.tiers]]
strategy = "ordered"
targets = ["pool:workers"]

[[routing.routes]]
model = "escalate-local"
privacy = "cloud_allowed"
pin_policy = "allow_context_escalation"
fallback_on = ["context_overflow"]
[[routing.routes.tiers]]
strategy = "ordered"
targets = ["pool:workers"]
[[routing.routes.tiers]]
strategy = "ordered"
targets = ["provider:zai"]

[observability]
log_level = "info"
"#,
        m0_uri = m0.uri(),
        m1_uri = m1.uri(),
    );
    let mut cfg =
        octoroute::gateway::fabric::FabricConfig::from_toml(&toml).expect("valid v4 config");
    // Swap provider endpoint to loopback mock URL after HTTPS validation.
    if let octoroute::gateway::fabric::ProviderRuntimeConfig::Http { endpoint, .. } =
        &mut cfg.providers.get_mut("zai").expect("zai").runtime
    {
        *endpoint = reqwest::Url::parse(&cloud.uri()).expect("mock url");
    }
    let app = fabric_gateway_app(
        FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("svc"),
    );

    // 1. Strict local route: Turn 1 pins to m1 (m0 is unhealthy), Turn 2 stays on m1,
    //    and context_overflow (max_tokens = 4000 > window - safety) fails closed without escalating.
    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "admin-secret",
        &[("x-octoroute-session", "strict-1")],
        Some(json!({"model": "strict-local", "messages": [{"role": "user", "content": "t1"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-member"], "m1");

    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "admin-secret",
        &[("x-octoroute-session", "strict-1")],
        Some(json!({"model": "strict-local", "messages": [{"role": "user", "content": "t2"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-member"], "m1");

    let (status, err, _) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "admin-secret",
        &[("x-octoroute-session", "strict-1")],
        Some(json!({
            "model": "strict-local",
            "max_tokens": 4000,
            "messages": [{"role": "user", "content": "too big"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "local_context_overflow");

    // 2. AllowContextEscalation: Turn 1 pins to pool:workers/m1, Turn 2 overflows context -> escalates to provider:zai & rebinds!
    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "admin-secret",
        &[("x-octoroute-session", "esc-1")],
        Some(json!({"model": "escalate-local", "messages": [{"role": "user", "content": "t1"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-target"], "pool:workers");

    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "admin-secret",
        &[("x-octoroute-session", "esc-1")],
        Some(json!({
            "model": "escalate-local",
            "max_tokens": 4000,
            "messages": [{"role": "user", "content": "overflow"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-target"], "provider:zai");

    let (status, esc_lease, _) = send_json(
        &app,
        Method::GET,
        "/v1/leases/esc-1",
        "admin-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(esc_lease["target"], "provider:zai");
}
