//! OpenCode Go provider profile: `x-opencode-session` propagation, User-Agent,
//! fail-closed stateless admission, and fallback behavior.

use super::*;
use crate::gateway::fabric::ProviderProfile;
use wiremock::matchers::header_exists;

fn expected_user_agent() -> &'static str {
    concat!("octoroute/", env!("CARGO_PKG_VERSION"))
}

fn opencode_go_config(server: &MockServer) -> FabricConfig {
    let mut config = single_provider_config(server, "zai");
    config.providers.get_mut("zai").expect("zai").profile = ProviderProfile::OpenCodeGo;
    config
}

#[tokio::test]
async fn opencode_go_forwards_octoroute_session_and_user_agent_headers() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer zai-test-key"))
        .and(header("x-opencode-session", "ses_alpha_01"))
        .and(header("user-agent", expected_user_agent()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-go-1",
            "model": "glm-5.3",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let service = service_from_config(
        opencode_go_config(&server),
        TestEnvironment::default()
            .with("OCTOROUTE_API_KEY", "inbound-test-key")
            .with("ZAI_API_KEY", "zai-test-key"),
    )
    .expect("service");
    let mut req_headers = headers();
    req_headers.insert(
        "x-octoroute-session",
        HeaderValue::from_static("ses_alpha_01"),
    );

    let response = service
        .handle_chat(&req_headers, portable_cloud_request())
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("x-octoroute-session")
            .and_then(|v| v.to_str().ok()),
        Some("ses_alpha_01")
    );
    assert_eq!(
        response
            .headers()
            .get("x-octoroute-provider")
            .and_then(|v| v.to_str().ok()),
        Some("zai")
    );
}

#[tokio::test]
async fn opencode_go_accepts_inbound_opencode_session_header_and_pins_session() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("x-opencode-session", "ses_native_02"))
        .and(header("user-agent", expected_user_agent()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-go-2",
            "model": "glm-5.3",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let service = service_from_config(
        opencode_go_config(&server),
        TestEnvironment::default()
            .with("OCTOROUTE_API_KEY", "inbound-test-key")
            .with("ZAI_API_KEY", "zai-test-key"),
    )
    .expect("service");
    let mut req_headers = headers();
    req_headers.insert(
        "x-opencode-session",
        HeaderValue::from_static("ses_native_02"),
    );

    let response = service
        .handle_chat(&req_headers, portable_cloud_request())
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("x-octoroute-session")
            .and_then(|v| v.to_str().ok()),
        Some("ses_native_02")
    );
}

#[tokio::test]
async fn opencode_go_rejects_stateless_request_before_credentials_and_falls_forward() {
    let go_server = MockServer::start().await;
    let fallback_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&go_server)
        .await;

    // 1. Single-step route fails closed as `provider_incompatible` without touching credentials.
    let env = TestEnvironment::default()
        .with("OCTOROUTE_API_KEY", "inbound-test-key")
        .with("ZAI_API_KEY", "zai-test-key");
    let service =
        service_from_config(opencode_go_config(&go_server), env.clone()).expect("service");
    let response = service
        .handle_chat(&headers(), portable_cloud_request())
        .await;
    assert_eq!(response.status(), 503);
    let body: Value = serde_json::from_slice(&response_body(response).await).expect("JSON");
    assert_eq!(body["error"]["code"], "provider_incompatible");
    assert!(
        !env.reads().iter().any(|name| name == "ZAI_API_KEY"),
        "stateless rejection must happen before resolving provider credentials"
    );

    // 2. Multi-step route with `incompatible` fallback skips OpenCode Go cleanly, and
    // non-OpenCodeGo providers do not receive `x-opencode-session`.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("user-agent", expected_user_agent()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-fallback",
            "model": "openrouter/auto",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "fallback"}, "finish_reason": "stop"}]
        })))
        .expect(1)
        .mount(&fallback_server)
        .await;

    let mut config = opencode_go_config(&go_server);
    set_provider_endpoint(
        &mut config,
        "openrouter",
        Url::parse(&format!("{}/", fallback_server.uri())).expect("fallback url"),
    );
    let route = config.routes.get_mut("cloud-sota").expect("cloud-sota");
    route.fallback_on.insert(FallbackTrigger::Incompatible);
    route.set_ordered_targets(vec![
        RouteTarget::Provider("zai".to_string()),
        RouteTarget::Provider("openrouter".to_string()),
    ]);

    let service = service_from_config(
        config,
        TestEnvironment::default()
            .with("OCTOROUTE_API_KEY", "inbound-test-key")
            .with("ZAI_API_KEY", "zai-test-key")
            .with("OPENROUTER_API_KEY", "openrouter-test-key"),
    )
    .expect("service");

    let response = service
        .handle_chat(&headers(), portable_cloud_request())
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("x-octoroute-provider")
            .and_then(|v| v.to_str().ok()),
        Some("openrouter")
    );
    let recorded = fallback_server
        .received_requests()
        .await
        .expect("recorded requests");
    assert!(
        recorded[0].headers.get("x-opencode-session").is_none(),
        "non-OpenCodeGo providers must not receive x-opencode-session"
    );
}

#[tokio::test]
async fn passthrough_provider_does_not_leak_session_header_and_readiness_sends_user_agent() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("user-agent", expected_user_agent()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header_exists("user-agent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-plain",
            "model": "glm-5.3",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "plain"}, "finish_reason": "stop"}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let service = service_from_config(
        single_enabled_provider_config(&server, "zai"),
        TestEnvironment::default()
            .with("OCTOROUTE_API_KEY", "inbound-test-key")
            .with("ZAI_API_KEY", "zai-test-key"),
    )
    .expect("service");

    let readiness = service.readiness().await;
    assert_eq!(readiness.providers()["zai"], ProviderAdmissionState::Ready);

    let mut req_headers = headers();
    req_headers.insert(
        "x-octoroute-session",
        HeaderValue::from_static("ses_plain_1"),
    );
    let response = service
        .handle_chat(&req_headers, portable_cloud_request())
        .await;
    assert_eq!(response.status(), 200);
    let recorded = server.received_requests().await.expect("recorded requests");
    let chat_req = recorded
        .iter()
        .find(|req| req.url.path() == "/chat/completions")
        .expect("chat request");
    assert!(
        chat_req.headers.get("x-opencode-session").is_none(),
        "passthrough providers must not receive x-opencode-session"
    );
}
