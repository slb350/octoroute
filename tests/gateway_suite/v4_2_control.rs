//! End-to-end v4.2 control-plane integration tests (cooldown clear, extended usage, reload).

use super::v4_support::{EnvMap, send_json, v4_config};
use axum::http::{Method, StatusCode};
use octoroute::gateway::fabric::{FabricGatewayService, fabric_gateway_app};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[tokio::test]
async fn admin_cooldown_clear_immediately_unblocks_429_cooled_provider() {
    let kimi = MockServer::start().await;
    let unused = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "300")
                .set_body_json(
                    json!({"error": {"type": "rate_limit_error", "message": "slow down"}}),
                ),
        )
        .up_to_n_times(1)
        .mount(&kimi)
        .await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_ok",
            "type": "message",
            "role": "assistant",
            "model": "k3",
            "content": [{"type": "text", "text": "recovered"}],
            "usage": {"input_tokens": 5, "output_tokens": 3}
        })))
        .mount(&kimi)
        .await;

    let cfg = v4_config(&kimi.uri(), &unused.uri(), &unused.uri(), &unused.uri());
    let app = fabric_gateway_app(
        FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("service"),
    );

    // 1. Trigger a 429 cooldown on kimi.
    let (s, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/messages",
        "worker-secret",
        &[],
        Some(json!({
            "model": "anthropic-direct",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "hi"}]
        })),
    )
    .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);

    // 2. Subsequent request is rejected locally due to active cooldown.
    let (s, b, _) = send_json(
        &app,
        Method::POST,
        "/v1/messages",
        "worker-secret",
        &[],
        Some(json!({
            "model": "anthropic-direct",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "hi again"}]
        })),
    )
    .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(b["error"]["code"], "provider_rate_limited");

    // 3. Orchestrator cannot clear cooldown (admin only); unknown provider returns 404.
    let (s, _, _) = send_json(
        &app,
        Method::DELETE,
        "/v1/providers/kimi/cooldown",
        "orch-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, b, _) = send_json(
        &app,
        Method::DELETE,
        "/v1/providers/unknown/cooldown",
        "admin-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(b["error"]["code"], "unknown_provider");

    // 4. Admin clears cooldown -> cleared: true, second clear -> cleared: false.
    let (s, b, _) = send_json(
        &app,
        Method::DELETE,
        "/v1/providers/kimi/cooldown",
        "admin-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "clear body={b}");
    assert_eq!(b, json!({"provider": "kimi", "cleared": true}));

    let (s, b, _) = send_json(
        &app,
        Method::DELETE,
        "/v1/providers/kimi/cooldown",
        "admin-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b, json!({"provider": "kimi", "cleared": false}));

    // 5. Next request immediately succeeds against kimi.
    let (s, b, _) = send_json(
        &app,
        Method::POST,
        "/v1/messages",
        "worker-secret",
        &[],
        Some(json!({
            "model": "anthropic-direct",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "after clear"}]
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "recovered body={b}");
}

#[tokio::test]
async fn usage_query_supports_route_until_and_error_requests_accounting() {
    let kimi = MockServer::start().await;
    let openai = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(502).set_body_json(json!({
            "error": {"type": "api_error", "message": "upstream bad gateway"}
        })))
        .up_to_n_times(1)
        .mount(&kimi)
        .await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_ok",
            "type": "message",
            "role": "assistant",
            "model": "k3",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 30, "output_tokens": 10}
        })))
        .mount(&kimi)
        .await;

    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp_1",
            "status": "completed",
            "usage": {"input_tokens": 40, "output_tokens": 12}
        })))
        .mount(&openai)
        .await;

    let cfg = v4_config(&kimi.uri(), &kimi.uri(), &kimi.uri(), &openai.uri());
    let app = fabric_gateway_app(
        FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("service"),
    );

    // 1 error + 1 success on `anthropic-direct`, 1 success on `responses-direct`.
    let (s, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/messages",
        "worker-secret",
        &[],
        Some(json!({
            "model": "anthropic-direct",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "fail"}]
        })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);

    let (s, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/messages",
        "worker-secret",
        &[],
        Some(json!({
            "model": "anthropic-direct",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "succeed"}]
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/responses",
        "worker-secret",
        &[],
        Some(json!({"model": "responses-direct", "input": "hi"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Invalid `until` returns 400 invalid_until_timestamp.
    let (s, b, _) = send_json(
        &app,
        Method::GET,
        "/v1/usage?until=not-a-timestamp",
        "orch-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "body={b}");
    assert_eq!(b["error"]["code"], "invalid_until_timestamp");

    // Filter by route=anthropic-direct and future `until` -> 2 requests, 1 error_request, 30 input tokens.
    let (s, b, _) = send_json(
        &app,
        Method::GET,
        "/v1/usage?route=anthropic-direct&until=2099-01-01T00:00:00Z",
        "orch-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "usage body={b}");
    assert_eq!(b["totals"]["requests"], 2);
    assert_eq!(b["totals"]["error_requests"], 1);
    assert_eq!(b["totals"]["input_tokens"], 30);
    assert_eq!(b["totals"]["output_tokens"], 10);

    // Filter with `until` in the past -> 0 requests.
    let (s, b, _) = send_json(
        &app,
        Method::GET,
        "/v1/usage?route=anthropic-direct&until=2000-01-01T00:00:00Z",
        "orch-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["totals"]["requests"], 0);
}

#[tokio::test]
async fn admin_reload_preserves_loaded_model_metrics_and_updates_local_client_policy() {
    let strata = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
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
            "id": "c1",
            "model": "qwen3-coder",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        })))
        .mount(&strata)
        .await;

    let dir = tempfile::TempDir::new().expect("tempdir");
    let config_path = dir.path().join("config.toml");
    let dotenv_path = dir.path().join(".env");
    let db_path = dir.path().join("state.sqlite");
    std::fs::write(&dotenv_path, "ADMIN_KEY=admin-secret\n").expect("write .env");

    let make_toml = |trusted_cidrs: &str| {
        format!(
            r#"
config_version = 4
[server]
host = "127.0.0.1"
port = 8081
state_db = {:?}
trusted_local_cidrs = {trusted_cidrs}
[[server.clients]]
name = "operator"
api_key_env = "ADMIN_KEY"
role = "admin"
[fabric]
[[fabric.resource_groups]]
name = "studio"
max_in_flight = 1
prefer_loaded_model = true
[[fabric.local_pools]]
name = "strata-pool"
probe_mode = "strata"
health_path = "health"
status_path = "v1/status"
context_admission = "estimate"
model = "qwen3-coder"
model_revision = "rev-1"
context_window = 65536
context_safety_tokens = 1024
default_max_output_tokens = 4096
capabilities = ["chat"]
[[fabric.local_pools.members]]
name = "studio-0"
base_url = {:?}
resource_group = "studio"
max_in_flight = 1
[routing]
default_model = "strata-local"
[[routing.routes]]
model = "strata-local"
privacy = "local_only"
[[routing.routes.tiers]]
targets = ["pool:strata-pool"]
"#,
            db_path.display().to_string(),
            format!("{}/", strata.uri()),
        )
    };

    std::fs::write(&config_path, make_toml("[]")).expect("write initial config");
    let initial = octoroute::gateway::fabric::FabricConfig::from_toml(
        &std::fs::read_to_string(&config_path).expect("read"),
    )
    .expect("cfg");
    let env = octoroute::gateway::env::DotenvEnvironment::from_optional_path(
        &dotenv_path,
        octoroute::gateway::env::ProcessEnvironment,
    )
    .expect("env");
    let service = FabricGatewayService::from_config_path(
        initial,
        env,
        config_path.clone(),
        dotenv_path.clone(),
    )
    .expect("service");
    let app = fabric_gateway_app(service);

    // Warm the resource group and increment Prometheus pool + token counters.
    let (s, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "admin-secret",
        &[],
        Some(json!({"model": "strata-local", "messages": [{"role": "user", "content": "hi"}]})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Reload config adding `trusted_local_cidrs = ["100.64.0.0/10"]`.
    std::fs::write(&config_path, make_toml("[\"100.64.0.0/10\"]")).expect("write reloaded");
    let (s, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/admin/reload",
        "admin-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // `loaded_model` on `studio` must survive reload in GET /v1/budget.
    let (s, budget, _) =
        send_json(&app, Method::GET, "/v1/budget", "admin-secret", &[], None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(budget["resource_groups"][0]["loaded_model"], "qwen3-coder");

    // Cumulative Prometheus counters must survive reload in GET /metrics.
    let resp = tower::ServiceExt::oneshot(
        app.clone(),
        axum::http::Request::builder()
            .method(Method::GET)
            .uri("/metrics")
            .header(axum::http::header::AUTHORIZATION, "Bearer admin-secret")
            .body(axum::body::Body::empty())
            .expect("metrics req"),
    )
    .await
    .expect("metrics resp");
    assert_eq!(resp.status(), StatusCode::OK);
    let metrics_text = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("bytes")
            .to_vec(),
    )
    .expect("utf8");
    assert!(
        metrics_text.contains(
            "octoroute_fabric_pool_admissions_total{pool=\"strata-pool\",state=\"admitted\"} 1"
        ),
        "metrics after reload:\n{metrics_text}"
    );
    assert!(
        metrics_text.contains(
            "octoroute_fabric_tokens_total{target=\"pool:strata-pool\",kind=\"input\"} 11"
        ),
        "token metrics after reload:\n{metrics_text}"
    );

    // Local pool inference continues working on the reloaded local_client.
    let (s, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "admin-secret",
        &[],
        Some(
            json!({"model": "strata-local", "messages": [{"role": "user", "content": "hi again"}]}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}
