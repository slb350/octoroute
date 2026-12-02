//! Token counting and context-window admission.

use super::local_pool_tests::{
    EmptyEnvironment, mount_probes_ready, mount_ready, request, single_member_pool, worker_pool,
};
use super::{LlamaCppPool, PoolAdmissionState};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

/// Mount health and slots as ready, and assert the token-count endpoint is
/// never called.
async fn mount_ready_but_never_counted(server: &MockServer) {
    mount_probes_ready(server).await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions/input_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 1})))
        .expect(0)
        .mount(server)
        .await;
}

#[tokio::test]
async fn exact_pool_context_budget_rejects_before_chat_dispatch() {
    let server = MockServer::start().await;
    mount_ready(&server, 120_000, 16_000).await;
    let pool = LlamaCppPool::new(&single_member_pool(&server), &EmptyEnvironment).expect("pool");

    let outcome = pool
        .try_admit(&request(16_000))
        .await
        .expect("admission state");
    assert_eq!(outcome.state(), PoolAdmissionState::ContextOverflow);
}

/// When the output reservation alone fills the context window, no token count
/// can change the verdict, so no member is probed and no prompt is disclosed.
#[tokio::test]
async fn deterministic_context_overflow_rejects_before_any_member_is_probed() {
    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    for server in &servers {
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
            .expect(0)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/slots"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!([{"is_processing": false}])),
            )
            .expect(0)
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions/input_tokens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 1})))
            .expect(0)
            .mount(server)
            .await;
    }
    let config = worker_pool(&servers);
    // context_window - context_safety_tokens leaves nothing for the prompt, and
    // a non-empty prompt is at least one token.
    let output_tokens = config.context_window - config.context_safety_tokens;
    let pool = LlamaCppPool::new(&config, &EmptyEnvironment).expect("pool");

    let outcome = pool
        .try_admit(&request(output_tokens))
        .await
        .expect("admission state");

    assert_eq!(outcome.state(), PoolAdmissionState::ContextOverflow);
}

/// `/v1/chat/completions/input_tokens` applies the chat template, so a 400 is a
/// verdict on the request. Every equivalent member would answer the same way:
/// retrying discloses the prompt again for nothing, and reporting it as member
/// ill-health spills it to a paid provider on a `cloud_allowed` route.
#[tokio::test]
async fn token_count_request_rejection_is_not_retried_against_the_next_member() {
    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    mount_probes_ready(&servers[0]).await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions/input_tokens"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "template"})))
        .expect(1)
        .mount(&servers[0])
        .await;
    mount_ready_but_never_counted(&servers[1]).await;
    mount_ready_but_never_counted(&servers[2]).await;

    let pool = LlamaCppPool::new(&worker_pool(&servers), &EmptyEnvironment).expect("pool");
    let outcome = pool
        .try_admit(&request(16_000))
        .await
        .expect("admission state");

    assert_eq!(outcome.state(), PoolAdmissionState::Incompatible);
}

/// A 5xx or a missing endpoint still describes the member, so the next member
/// is tried and the pool reports the token count as unavailable rather than
/// blaming the request.
#[tokio::test]
async fn token_count_server_error_still_falls_through_to_the_next_member() {
    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    for status in [500, 404] {
        for server in &servers {
            mount_probes_ready(server).await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions/input_tokens"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(server)
                .await;
        }

        let pool = LlamaCppPool::new(&worker_pool(&servers), &EmptyEnvironment).expect("pool");
        let outcome = pool
            .try_admit(&request(16_000))
            .await
            .expect("admission state");

        assert_eq!(
            outcome.state(),
            PoolAdmissionState::TokenCountUnavailable,
            "status {status} describes the member, not the request"
        );
        for server in &servers {
            server.verify().await;
            server.reset().await;
        }
    }
}

/// Every status the token-count classifier names reaches a state no other status
/// in the list reaches, so dropping an arm cannot pass unnoticed. The classes
/// are deliberately different: a credential rejection has to surface, load has
/// to fall forward on `busy`, a timeout is a transport failure, an absent
/// endpoint is unavailability, and anything else 4xx is a verdict on the body.
#[tokio::test]
async fn each_token_count_status_class_reaches_its_own_admission_state() {
    let server = MockServer::start().await;
    for (status, expected) in [
        (400, PoolAdmissionState::Incompatible),
        (401, PoolAdmissionState::Unauthenticated),
        (403, PoolAdmissionState::Unauthenticated),
        (404, PoolAdmissionState::TokenCountUnavailable),
        (407, PoolAdmissionState::Unauthenticated),
        (408, PoolAdmissionState::Unhealthy),
        (422, PoolAdmissionState::Incompatible),
        (429, PoolAdmissionState::Busy),
        (500, PoolAdmissionState::TokenCountUnavailable),
        (501, PoolAdmissionState::TokenCountUnavailable),
    ] {
        mount_probes_ready(&server).await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions/input_tokens"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        let pool =
            LlamaCppPool::new(&single_member_pool(&server), &EmptyEnvironment).expect("pool");

        let outcome = pool.try_admit(&request(16_000)).await.expect("admission");

        assert_eq!(outcome.state(), expected, "token count answered {status}");
        server.verify().await;
        server.reset().await;
    }
}

/// Readiness has to separate the same classes as admission. A pool whose members
/// all reject the configured credential must not report as merely unhealthy on
/// `/health/ready`, which is the operator's only sight of the condition.
#[tokio::test]
async fn each_token_count_status_class_reaches_its_own_readiness_state() {
    let server = MockServer::start().await;
    for (status, expected) in [
        (401, PoolAdmissionState::Unauthenticated),
        (408, PoolAdmissionState::Unhealthy),
        (429, PoolAdmissionState::Busy),
        (404, PoolAdmissionState::TokenCountUnavailable),
    ] {
        mount_probes_ready(&server).await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions/input_tokens"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        let pool =
            LlamaCppPool::new(&single_member_pool(&server), &EmptyEnvironment).expect("pool");

        assert_eq!(
            pool.readiness_state().await,
            expected,
            "token count answered {status}"
        );
        server.verify().await;
        server.reset().await;
    }
}

/// Every member of a pool is configured from the same environment, so a rotated
/// key fails on all of them. Trying the rest turns one visible credential error
/// into a pool that merely looks sick, and `unhealthy` is in the default
/// fallback set: the prompt and the spend go to a paid provider silently.
#[tokio::test]
async fn token_count_credential_rejection_is_not_retried_against_the_next_member() {
    let servers = [
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    ];
    mount_probes_ready(&servers[0]).await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions/input_tokens"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&servers[0])
        .await;
    mount_ready_but_never_counted(&servers[1]).await;
    mount_ready_but_never_counted(&servers[2]).await;

    let pool = LlamaCppPool::new(&worker_pool(&servers), &EmptyEnvironment).expect("pool");
    let outcome = pool.try_admit(&request(16_000)).await.expect("admission");

    assert_eq!(outcome.state(), PoolAdmissionState::Unauthenticated);
}

#[tokio::test]
async fn anthropic_messages_admit_uses_messages_url_injects_max_tokens_and_skips_openai_token_count()
 {
    use super::{ContextAdmissionMode, LocalCapability, local_pool::LocalAdmitOptions};
    use crate::gateway::request::{GatewayRequest, InboundProtocol};
    use serde_json::Value;

    let server = MockServer::start().await;
    mount_ready_but_never_counted(&server).await;

    let mut config = single_member_pool(&server);
    let pool_without_messages = LlamaCppPool::new(&config, &EmptyEnvironment).expect("pool");

    let anthropic_no_max = GatewayRequest::parse_for_protocol(
        &serde_json::to_vec(&json!({
            "model": "worker",
            "messages": [{"role": "user", "content": "hello local anthropic"}]
        }))
        .expect("json"),
        InboundProtocol::AnthropicMessages,
    )
    .expect("anthropic request");

    assert_eq!(
        pool_without_messages
            .try_admit(&anthropic_no_max)
            .await
            .expect("outcome")
            .state(),
        PoolAdmissionState::Incompatible
    );

    config.capabilities.insert(LocalCapability::Messages);
    config.context_admission = ContextAdmissionMode::Exact;
    let pool = LlamaCppPool::new(&config, &EmptyEnvironment).expect("pool");

    let admitted = pool
        .try_admit_with_options(
            &anthropic_no_max,
            LocalAdmitOptions {
                anthropic_beta: Some("interleaved-thinking-2025-05-14"),
                ..LocalAdmitOptions::default()
            },
        )
        .await
        .expect("admission")
        .into_lease()
        .expect("admitted lease");

    assert_eq!(admitted.chat_url().path(), "/v1/messages");
    assert_eq!(admitted.member_max_active_sessions(), 1);
    let (_client, target_url, _api_key, body, protocol, beta, _deadlines, permits) =
        admitted.into_transport_parts();
    drop(permits);
    assert_eq!(target_url.path(), "/v1/messages");
    assert_eq!(protocol, InboundProtocol::AnthropicMessages);
    assert_eq!(beta.as_deref(), Some("interleaved-thinking-2025-05-14"));

    let parsed: Value = serde_json::from_slice(&body).expect("serialized body");
    assert_eq!(parsed["model"], "coding-worker-model");
    assert_eq!(parsed["max_tokens"], config.default_max_output_tokens);
    assert!(
        parsed.get("reasoning_effort").is_none(),
        "must not inject OpenAI reasoning_effort into Anthropic body: {parsed}"
    );

    // `max_tokens: null` must also be replaced once without duplicate JSON keys.
    let nulled_max = GatewayRequest::parse_for_protocol(
        &serde_json::to_vec(&json!({
            "model": "worker",
            "max_tokens": null,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .expect("json"),
        InboundProtocol::AnthropicMessages,
    )
    .expect("request");
    let lease_null = pool
        .try_admit(&nulled_max)
        .await
        .expect("admission")
        .into_lease()
        .expect("lease");
    let (_, _, _, body_null, _, _, _, permits_null) = lease_null.into_transport_parts();
    drop(permits_null);
    let raw_null = std::str::from_utf8(&body_null).expect("utf8");
    assert_eq!(raw_null.matches("\"max_tokens\"").count(), 1, "{raw_null}");
    let parsed_null: Value = serde_json::from_str(raw_null).expect("body_null");
    assert_eq!(parsed_null["max_tokens"], config.default_max_output_tokens);

    // Caller-provided max_tokens must be preserved.
    let explicit_max = GatewayRequest::parse_for_protocol(
        &serde_json::to_vec(&json!({
            "model": "worker",
            "max_tokens": 512,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .expect("json"),
        InboundProtocol::AnthropicMessages,
    )
    .expect("request");
    let lease2 = pool
        .try_admit(&explicit_max)
        .await
        .expect("admission")
        .into_lease()
        .expect("lease");
    let (_, _, _, body2, _, _, _, permits2) = lease2.into_transport_parts();
    drop(permits2);
    let parsed2: Value = serde_json::from_slice(&body2).expect("body2");
    assert_eq!(parsed2["max_tokens"], 512);

    // Byte estimate is enforced when context_admission != Skip.
    let huge_prompt = "x".repeat(usize::try_from(config.context_window * 3).expect("usize"));
    let oversized = GatewayRequest::parse_for_protocol(
        &serde_json::to_vec(&json!({
            "model": "worker",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": huge_prompt}]
        }))
        .expect("json"),
        InboundProtocol::AnthropicMessages,
    )
    .expect("oversized");
    assert_eq!(
        pool.try_admit(&oversized).await.expect("outcome").state(),
        PoolAdmissionState::ContextOverflow
    );

    // When context_admission == Skip, input token estimate is 0 so large body fits.
    config.context_admission = ContextAdmissionMode::Skip;
    let skip_pool = LlamaCppPool::new(&config, &EmptyEnvironment).expect("skip pool");
    assert_eq!(
        skip_pool
            .try_admit(&oversized)
            .await
            .expect("skip outcome")
            .state(),
        PoolAdmissionState::Ready
    );
}
