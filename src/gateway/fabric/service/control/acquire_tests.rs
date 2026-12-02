use super::*;
use crate::gateway::{
    auth::{AuthenticatedClient, ClientRole},
    env::Environment,
    fabric::{
        ContextAdmissionMode, FabricConfig, FabricTransport, LocalProbeMode,
        ProviderCredentialConfig,
    },
    request::InboundProtocol,
};
use axum::{
    body::Bytes,
    http::{HeaderMap, HeaderValue, StatusCode, header::AUTHORIZATION},
};
use reqwest::Url;
use secrecy::SecretString;

struct DummyEnv;
impl Environment for DummyEnv {
    fn get(&self, name: &str) -> Option<SecretString> {
        (name == "OCTOROUTE_API_KEY").then(|| SecretString::from("test-secret".to_string()))
    }
}

fn admin_client() -> AuthenticatedClient {
    AuthenticatedClient {
        name: "admin".to_string(),
        role: ClientRole::Admin,
        allowed_routes: None,
        force_local_only: false,
        requests_per_minute: 120,
    }
}

fn http_runtime(protocol: ProviderProtocol) -> ProviderRuntimeConfig {
    ProviderRuntimeConfig::Http {
        endpoint: Url::parse("https://api.example.com/v1").expect("url"),
        protocol,
        credential: ProviderCredentialConfig::Environment("KEY".to_string()),
    }
}

#[test]
fn provider_lease_mode_and_protocol_covers_all_runtime_mode_and_protocol_pairs() {
    let ext = ProviderRuntimeConfig::ExternalManaged;
    let codex = ProviderRuntimeConfig::CodexCli {
        executable: "codex".to_string(),
    };
    let oa = http_runtime(ProviderProtocol::OpenAi);
    let anth = http_runtime(ProviderProtocol::Anthropic);
    let resp = http_runtime(ProviderProtocol::OpenAiResponses);

    let modes = [None, Some(LeaseMode::Proxy), Some(LeaseMode::Native)];
    let protos = [
        None,
        Some(LeaseProtocol::ChatCompletions),
        Some(LeaseProtocol::AnthropicMessages),
        Some(LeaseProtocol::OpenAiResponses),
    ];

    for mode in modes {
        for proto in protos {
            let got_ext = provider_lease_mode_and_protocol(&ext, mode, proto);
            let exp_ext = match (mode, proto) {
                (None | Some(LeaseMode::Native), None) => Some((LeaseMode::Native, None)),
                _ => None,
            };
            assert_eq!(got_ext, exp_ext, "ExternalManaged ({mode:?}, {proto:?})");

            let got_codex = provider_lease_mode_and_protocol(&codex, mode, proto);
            let exp_codex = match (mode, proto) {
                (Some(LeaseMode::Native), _) => None,
                (_, None) => Some((LeaseMode::Proxy, Some("codex_cli".to_string()))),
                (_, Some(LeaseProtocol::ChatCompletions)) => {
                    Some((LeaseMode::Proxy, Some("chat_completions".to_string())))
                }
                _ => None,
            };
            assert_eq!(got_codex, exp_codex, "CodexCli ({mode:?}, {proto:?})");

            for (label, rt, p_proto) in [
                ("OpenAi", &oa, ProviderProtocol::OpenAi),
                ("Anthropic", &anth, ProviderProtocol::Anthropic),
                ("OpenAiResponses", &resp, ProviderProtocol::OpenAiResponses),
            ] {
                let got = provider_lease_mode_and_protocol(rt, mode, proto);
                let exp = if mode == Some(LeaseMode::Native) {
                    None
                } else {
                    match (p_proto, proto) {
                        (p, None) => Some((LeaseMode::Proxy, Some(p.as_str().to_string()))),
                        (
                            ProviderProtocol::OpenAi | ProviderProtocol::Anthropic,
                            Some(LeaseProtocol::ChatCompletions),
                        ) => Some((LeaseMode::Proxy, Some("chat_completions".to_string()))),
                        (ProviderProtocol::Anthropic, Some(LeaseProtocol::AnthropicMessages)) => {
                            Some((LeaseMode::Proxy, Some("anthropic_messages".to_string())))
                        }
                        (
                            ProviderProtocol::OpenAiResponses,
                            Some(LeaseProtocol::OpenAiResponses),
                        ) => Some((LeaseMode::Proxy, Some("open_ai_responses".to_string()))),
                        _ => None,
                    }
                };
                assert_eq!(got, exp, "{label} ({mode:?}, {proto:?})");
            }
        }
    }
}

#[tokio::test]
async fn messages_only_pool_lease_and_dispatch_protocol_pinning_enforce_wire_contracts() {
    let mut cfg =
        FabricConfig::from_toml(include_str!("../../../../../config.toml")).expect("config");
    cfg.server.state_db = ":memory:".to_string();
    let workers = cfg.local_pools.get_mut("workers").expect("workers");
    workers.probe_mode = LocalProbeMode::Strata;
    workers.context_admission = ContextAdmissionMode::Skip;
    workers.status_path = None;
    workers.capabilities.clear();
    workers.capabilities.insert(LocalCapability::Messages);
    let svc = FabricGatewayService::<FabricTransport>::from_config(cfg, DummyEnv).expect("svc");
    svc.runtime()
        .pools
        .get("workers")
        .expect("workers pool")
        .mark_members_ready_for_test()
        .await;

    let mk_payload = |id: &str, protocol: Option<LeaseProtocol>| AcquireLeasePayload {
        route: "worker".to_string(),
        privacy: None,
        protocol,
        mode: None,
        exclude_targets: Vec::new(),
        job_id: None,
        ttl_s: Some(60),
        lease_id: Some(id.to_string()),
    };

    // 1. Omitting protocol on a Messages-only pool succeeds with unbound protocol = None.
    let unbound = svc
        .acquire_lease(&admin_client(), mk_payload("msg-unbound", None))
        .await
        .expect("messages-only pool must accept protocol: None");
    assert_eq!(unbound.protocol, None);

    // 2. Requesting chat_completions on a Messages-only pool finds no eligible target.
    assert!(
        svc.acquire_lease(
            &admin_client(),
            mk_payload("msg-chat-fail", Some(LeaseProtocol::ChatCompletions)),
        )
        .await
        .is_err()
    );

    // 3. Requesting anthropic_messages succeeds and persists `protocol = "anthropic_messages"`.
    let pinned_msg = svc
        .acquire_lease(
            &admin_client(),
            mk_payload("msg-pinned", Some(LeaseProtocol::AnthropicMessages)),
        )
        .await
        .expect("messages-only pool must accept AnthropicMessages");
    assert_eq!(pinned_msg.protocol.as_deref(), Some("anthropic_messages"));

    // 4. Calling `/v1/chat/completions` with `anthropic_messages` lease fails with 409 session_protocol_mismatch.
    let mut msg_headers = HeaderMap::new();
    msg_headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer test-secret"),
    );
    msg_headers.insert(
        "x-octoroute-session",
        HeaderValue::from_static("msg-pinned"),
    );
    let chat_resp = svc
        .handle_chat(
            &msg_headers,
            Bytes::from_static(
                br#"{"model":"worker","messages":[{"role":"user","content":"hi"}]}"#,
            ),
        )
        .await;
    assert_eq!(chat_resp.status(), StatusCode::CONFLICT);
    let chat_err: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(chat_resp.into_body(), 8_192)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(chat_err["error"]["code"], "session_protocol_mismatch");

    // 5. Calling `/v1/messages` or `/v1/responses` with `chat_completions` lease fails with 409 session_protocol_mismatch.
    let chat_lease = svc
        .acquire_lease(
            &admin_client(),
            AcquireLeasePayload {
                route: "cloud-sota".to_string(),
                privacy: None,
                protocol: Some(LeaseProtocol::ChatCompletions),
                mode: None,
                exclude_targets: Vec::new(),
                job_id: None,
                ttl_s: Some(60),
                lease_id: Some("chat-pinned".to_string()),
            },
        )
        .await
        .expect("chat_completions cloud lease");
    assert_eq!(chat_lease.protocol.as_deref(), Some("chat_completions"));

    let mut chat_headers = HeaderMap::new();
    chat_headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer test-secret"),
    );
    chat_headers.insert(
        "x-octoroute-session",
        HeaderValue::from_static("chat-pinned"),
    );

    let msgs_resp = svc
        .handle_inference_bytes(
            &chat_headers,
            Bytes::from_static(
                br#"{"model":"cloud-sota","messages":[{"role":"user","content":"hi"}]}"#,
            ),
            InboundProtocol::AnthropicMessages,
        )
        .await;
    assert_eq!(msgs_resp.status(), StatusCode::CONFLICT);
    let msgs_err: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(msgs_resp.into_body(), 8_192)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(msgs_err["error"]["code"], "session_protocol_mismatch");

    let resp_resp = svc
        .handle_inference_bytes(
            &chat_headers,
            Bytes::from_static(br#"{"model":"cloud-sota","input":"hi"}"#),
            InboundProtocol::OpenAiResponses,
        )
        .await;
    assert_eq!(resp_resp.status(), StatusCode::CONFLICT);
    let resp_err: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_resp.into_body(), 8_192)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(resp_err["error"]["code"], "session_protocol_mismatch");
}
