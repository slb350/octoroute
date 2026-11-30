//! End-to-end v4 control-plane contracts: scoped auth, lane leases, quota hysteresis,
//! overrides, reactive 429 cooldowns, external_managed usage reporting, and atomic reload.

mod v4_support;

use axum::http::{Method, StatusCode};
use octoroute::gateway::fabric::{FabricConfig, FabricGatewayService, fabric_gateway_app};
use serde_json::json;
use tempfile::TempDir;
use v4_support::{EnvMap, send_json, v4_config};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[tokio::test]
async fn scoped_roles_block_worker_from_admin_control_and_disallowed_routes() {
    let server = MockServer::start().await;
    let cfg = v4_config(&server.uri(), &server.uri(), &server.uri(), &server.uri());
    let app = fabric_gateway_app(
        FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("svc"),
    );

    // Worker cannot call orchestrator or admin endpoints.
    for (m, uri) in [
        (Method::GET, "/v1/budget"),
        (Method::GET, "/v1/leases"),
        (Method::GET, "/v1/usage"),
        (Method::POST, "/v1/admin/reload"),
        (Method::GET, "/metrics"),
    ] {
        let (status, _, _) = send_json(&app, m, uri, "worker-secret", &[], None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "worker blocked on {uri}");
    }

    // Worker cannot dispatch a route outside its allowed_routes.
    let (status, body, _) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[],
        Some(json!({"model": "hybrid-factory", "messages": [{"role": "user", "content": "hi"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "route_not_allowed");

    // Orchestrator can read budget, cannot call admin reload or metrics.
    let (status, _, _) = send_json(&app, Method::GET, "/v1/budget", "orch-secret", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/admin/reload",
        "orch-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = send_json(&app, Method::GET, "/metrics", "orch-secret", &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Admin can access metrics.
    let (status, _, _) = send_json(&app, Method::GET, "/metrics", "admin-secret", &[], None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn quota_hysteresis_reactive_429_cooldown_pinned_sessions_and_exclude_targets_work_end_to_end()
 {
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

    // 1. Acquire a pinned lease for Kimi while Kimi is below 65% (at 40%).
    let (status, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/kimi/quota",
        "orch-secret",
        &[],
        Some(json!({
            "windows": [{"name": "weekly", "used_pct": 40.0, "resets_at": "2099-12-06T00:00:00Z"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, lease, _) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({
            "route": "oxygen-worker",
            "exclude_targets": ["provider:zai"],
            "job_id": "slice-7"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(lease["target"], "provider:kimi");
    let kimi_lease_id = lease["lease_id"].as_str().expect("lease id").to_string();

    // 2. Push Kimi to 70% (above 65% admit_cap_pct, below 75% hard_cap_pct).
    let (status, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/kimi/quota",
        "orch-secret",
        &[],
        Some(json!({
            "windows": [{"name": "weekly", "used_pct": 70.0, "resets_at": "2099-12-06T00:00:00Z"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Existing pinned Kimi session STILL succeeds cleanly (hysteresis up to 75%!).
    // Also exercises `stream_options` + `strict: false` + empty tool result against Anthropic!
    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("x-octoroute-session", &kimi_lease_id)],
        Some(json!({
            "model": "oxygen-worker",
            "stream_options": {"include_usage": true},
            "tools": [{"type": "function", "function": {"name": "sh", "parameters": {"type": "object"}, "strict": false}}],
            "messages": [
                {"role": "user", "content": "run fmt"},
                {"role": "assistant", "content": null, "reasoning_content": "checking", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "sh", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": ""}
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-provider"], "kimi");
    assert_eq!(headers["x-octoroute-session"], kimi_lease_id.as_str());

    // A NEW stateless request spills cleanly to zai because Kimi is at 70% >= 65% admit_cap!
    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[],
        Some(json!({"model": "oxygen-worker", "messages": [{"role": "user", "content": "new task"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-provider"], "zai");

    // 3. No-self-review + external_managed native lease with release usage reporting.
    let (status, native_lease, _) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({
            "route": "hybrid-factory",
            "exclude_targets": ["provider:kimi"],
            "job_id": "review-7"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(native_lease["mode"], "native");
    assert_eq!(native_lease["target"], "provider:codex-native");
    let native_id = native_lease["lease_id"].as_str().expect("id");

    let (status, released, _) = send_json(
        &app,
        Method::DELETE,
        &format!("/v1/leases/{native_id}"),
        "orch-secret",
        &[],
        Some(json!({
            "outcome": "completed",
            "usage": {"input_tokens": 5000, "output_tokens": 600, "cache_read_tokens": 3000}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(released["outcome"], "completed");
    assert_eq!(released["usage"]["input_tokens"], 5000);

    // 4. Push Kimi to 76% (>= hard_cap_pct): pinned session fails CLOSED (never silently switches to zai!).
    let (status, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/kimi/quota",
        "orch-secret",
        &[],
        Some(json!({
            "windows": [{"name": "weekly", "used_pct": 76.0, "resets_at": "2099-12-06T00:00:00Z"}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, err_body, err_headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("x-octoroute-session", &kimi_lease_id)],
        Some(
            json!({"model": "oxygen-worker", "messages": [{"role": "user", "content": "turn 2"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(err_body["error"]["code"], "provider_budget_exhausted");
    assert!(err_headers.contains_key("x-octoroute-reset-at"));

    // 5. Admin sets TTL override raising cap to 90% -> pinned Kimi session resumes immediately!
    let (status, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/kimi/override",
        "admin-secret",
        &[],
        Some(json!({"admit_cap_pct": 90.0, "hard_cap_pct": 95.0, "ttl_s": 3600, "reason": "squeeze"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, headers) = send_json(
        &app,
        Method::POST,
        "/v1/chat/completions",
        "worker-secret",
        &[("x-octoroute-session", &kimi_lease_id)],
        Some(
            json!({"model": "oxygen-worker", "messages": [{"role": "user", "content": "turn 3"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-octoroute-provider"], "kimi");

    // 6. Heartbeat extends lease TTL via HTTP control route, and DELETE override clears it.
    let (status, hb_body, _) = send_json(
        &app,
        Method::POST,
        &format!("/v1/leases/{kimi_lease_id}/heartbeat"),
        "orch-secret",
        &[],
        Some(json!({"ttl_s": 900})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hb_body["lease_id"], kimi_lease_id);

    let (status, cleared, _) = send_json(
        &app,
        Method::DELETE,
        "/v1/providers/kimi/override",
        "admin-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared["cleared"], true);
    let (status, cleared_again, _) = send_json(
        &app,
        Method::DELETE,
        "/v1/providers/kimi/override",
        "admin-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared_again["cleared"], false);

    // 7. When all route providers are capped, POST /v1/leases returns 429 with bounded Retry-After.
    let future_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("time")
        .as_secs()
        + 1_800;
    let (status, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/kimi/override",
        "admin-secret",
        &[],
        Some(json!({"drained": true, "ttl_s": 1800})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send_json(
        &app,
        Method::PUT,
        "/v1/providers/zai/override",
        "admin-secret",
        &[],
        Some(json!({"drained": true, "ttl_s": 1800})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, cap_err, cap_headers) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "orch-secret",
        &[],
        Some(json!({"route": "oxygen-worker"})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(cap_err["error"]["code"], "no_budget_eligible_target");
    assert!(cap_headers.contains_key("x-octoroute-reset-at"));
    let retry_after: u64 = cap_headers["retry-after"]
        .to_str()
        .expect("retry-after")
        .parse()
        .expect("u64");
    assert!(
        (1_700..=1_850).contains(&retry_after) && future_ts > 0,
        "retry-after should reflect ~1800s drain delta, got {retry_after}"
    );
}

#[tokio::test]
async fn reactive_429_sets_cooldown_so_subsequent_requests_skip_exhausted_provider() {
    let kimi = MockServer::start().await;
    let zai = MockServer::start().await;

    // Expect Kimi to be called ONLY ONCE across two consecutive requests!
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "120")
                .set_body_json(json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}})),
        )
        .expect(1)
        .mount(&kimi)
        .await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "z",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
        })))
        .expect(2)
        .mount(&zai)
        .await;

    let cfg = v4_config(&kimi.uri(), &zai.uri(), &zai.uri(), &zai.uri());
    let app = fabric_gateway_app(
        FabricGatewayService::from_config(cfg, EnvMap::standard()).expect("svc"),
    );

    for _ in 0..2 {
        let (status, _, headers) = send_json(
            &app,
            Method::POST,
            "/v1/chat/completions",
            "worker-secret",
            &[],
            Some(json!({"model": "oxygen-worker", "messages": [{"role": "user", "content": "hello"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["x-octoroute-provider"], "zai");
    }

    // Budget endpoint surfaces Kimi's active cooldown!
    let (status, budget, _) =
        send_json(&app, Method::GET, "/v1/budget", "orch-secret", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    let kimi_budget = budget["providers"]
        .as_array()
        .expect("providers")
        .iter()
        .find(|p| p["name"] == "kimi")
        .expect("kimi entry");
    assert!(kimi_budget["cooldown_until"].is_string());
    assert_eq!(kimi_budget["available_for_new_lease"], false);
}

#[tokio::test]
async fn admin_reload_atomically_swaps_config_while_preserving_sqlite_state() {
    let dir = TempDir::new().expect("tempdir");
    let config_path = dir.path().join("config.toml");
    let dotenv_path = dir.path().join(".env");
    let db_path = dir.path().join("state.sqlite");

    std::fs::write(&dotenv_path, "ADMIN_KEY=admin-secret\n").expect("write .env");
    let make_toml = |extra_route: bool| {
        let extra = if extra_route {
            r#"
[[routing.routes]]
model = "new-route"
privacy = "cloud_only"
[[routing.routes.tiers]]
targets = ["provider:codex-native"]
"#
        } else {
            ""
        };
        format!(
            r#"
config_version = 4
[server]
host = "127.0.0.1"
port = 8081
state_db = {:?}
[[server.clients]]
name = "operator"
api_key_env = "ADMIN_KEY"
role = "admin"
[fabric]
[[fabric.providers]]
name = "codex-native"
kind = "external_managed"
model = "gpt-5.6-sol"
max_active_sessions = 2
[routing]
default_model = "main-route"
[[routing.routes]]
model = "main-route"
privacy = "cloud_only"
[[routing.routes.tiers]]
targets = ["provider:codex-native"]
{extra}
"#,
            db_path.display().to_string()
        )
    };

    std::fs::write(&config_path, make_toml(false)).expect("write initial config");
    let initial = FabricConfig::from_toml(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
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

    // Acquire a lease before reload.
    let (status, lease, _) = send_json(
        &app,
        Method::POST,
        "/v1/leases",
        "admin-secret",
        &[],
        Some(json!({"route": "main-route"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let lease_id = lease["lease_id"].as_str().expect("id").to_string();

    // Update config on disk and trigger live reload.
    std::fs::write(&config_path, make_toml(true)).expect("write updated config");
    let (status, reload_body, _) = send_json(
        &app,
        Method::POST,
        "/v1/admin/reload",
        "admin-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reload_body["status"], "reloaded");

    // New route is immediately advertised in `/v1/models` AND pre-reload lease survived in SQLite!
    let (status, models, _) =
        send_json(&app, Method::GET, "/v1/models", "admin-secret", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(ids.contains(&"new-route"), "models after reload: {ids:?}");

    let (status, persisted, _) = send_json(
        &app,
        Method::GET,
        &format!("/v1/leases/{lease_id}"),
        "admin-secret",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(persisted["lease_id"], lease_id);
}
