//! Mutation discriminators for provider request preparation and lease identity.

use super::*;
use crate::gateway::fabric::FabricConfig;
use secrecy::SecretString;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy)]
struct ProviderEnvironment;

impl Environment for ProviderEnvironment {
    fn get(&self, name: &str) -> Option<SecretString> {
        match name {
            "ZAI_API_KEY" => Some(SecretString::from("zai-test-key".to_string())),
            "KIMI_API_KEY" => Some(SecretString::from("kimi-test-key".to_string())),
            _ => None,
        }
    }
}

fn config() -> FabricConfig {
    crate::gateway::fabric::test_support::example_config()
}

fn request(body: Value) -> GatewayRequest {
    GatewayRequest::parse(&serde_json::to_vec(&body).expect("request JSON"))
        .expect("gateway request")
}

fn built_body(config: &ProviderConfig, body: Value) -> Value {
    serde_json::from_slice(
        &build_open_ai_body(config, &request(body)).expect("OpenAI provider body"),
    )
    .expect("provider JSON")
}

#[test]
fn provider_defaults_never_overwrite_caller_controls() {
    let mut provider = config().providers["zai"].clone();
    provider.reasoning_effort = Some(ReasoningEffort::High);
    provider.temperature = Some(0.7);
    provider.max_tokens = Some(8_192);

    let caller_values = built_body(
        &provider,
        json!({
            "model": "cloud-sota",
            "messages": [{"role": "user", "content": "keep my controls"}],
            "reasoning_effort": "low",
            "temperature": 0.25,
            "max_tokens": 321
        }),
    );
    assert_eq!(caller_values["reasoning_effort"], "low");
    assert_eq!(caller_values["temperature"], 0.25);
    assert_eq!(caller_values["max_tokens"], 321);

    let completion_alias = built_body(
        &provider,
        json!({
            "model": "cloud-sota",
            "messages": [{"role": "user", "content": "keep the alias"}],
            "max_completion_tokens": 654
        }),
    );
    assert_eq!(completion_alias["max_completion_tokens"], 654);
    assert!(completion_alias.get("max_tokens").is_none());
}

#[test]
fn provider_reasoning_default_applies_only_without_a_caller_control() {
    let mut provider = config().providers["zai"].clone();
    provider.reasoning_effort = Some(ReasoningEffort::High);

    let without_control = built_body(
        &provider,
        json!({
            "model": "cloud-sota",
            "messages": [{"role": "user", "content": "use the provider default"}]
        }),
    );
    assert_eq!(without_control["reasoning_effort"], "high");

    let with_nested_control = built_body(
        &provider,
        json!({
            "model": "cloud-sota",
            "messages": [{"role": "user", "content": "use my reasoning control"}],
            "reasoning": {"enabled": true}
        }),
    );
    assert_eq!(with_nested_control["reasoning"], json!({"enabled": true}));
    assert!(with_nested_control.get("reasoning_effort").is_none());
}

#[test]
fn openrouter_auto_policy_writes_the_current_cost_tier_and_owns_every_steering_field() {
    let provider = config().providers["openrouter"].clone();

    let body = built_body(
        &provider,
        json!({
            "model": "cloud-sota",
            "messages": [{"role": "user", "content": "steer the router"}],
            "plugins": [
                {"id": "preserved-plugin", "setting": true},
                {
                    "id": "auto-router",
                    "cost_tier": "low",
                    "cost_quality_tradeoff": 0,
                    "allowed_models": ["openai/*"],
                    "excluded_models": ["anthropic/*"],
                    "enabled": false,
                    "pin_model": true,
                    "future_setting": 1
                }
            ]
        }),
    );

    // Every client steering field is removed and the server-owned cost band
    // written. A client `cost_tier` would otherwise override the policy
    // (OpenRouter gives `cost_tier` precedence over the deprecated
    // `cost_quality_tradeoff`); `excluded_models` narrows the model set the
    // way `allowed_models` does; `enabled: false` switches the policy off;
    // and `pin_model` reuses a model named by client-supplied history. A
    // field with no known steering meaning is preserved like any other.
    assert_eq!(
        body["plugins"],
        json!([
            {"id": "preserved-plugin", "setting": true},
            {"id": "auto-router", "cost_tier": "low", "future_setting": 1}
        ])
    );
}

#[test]
fn openrouter_auto_policy_installs_the_current_parameter_when_no_plugin_was_sent() {
    let provider = config().providers["openrouter"].clone();

    let body = built_body(
        &provider,
        json!({
            "model": "cloud-sota",
            "messages": [{"role": "user", "content": "install the policy"}]
        }),
    );

    assert_eq!(
        body["plugins"],
        json!([{"id": "auto-router", "cost_tier": "low"}])
    );
}

#[test]
fn duplicate_owned_router_plugins_still_fail_closed() {
    // Each slug's own plugin id is the one the profile writes its policy
    // under, so duplicates of that id make the policy ambiguous no matter
    // which Auto Router slug is configured; entries under another slug's id
    // are inert upstream and stay preserved (see tests::openrouter_cost_tier).
    for (model, owned_id) in [
        ("openrouter/auto", "auto-router"),
        ("openrouter/auto-beta", "auto-beta-router"),
    ] {
        let mut provider = config().providers["openrouter"].clone();
        provider.model = model.to_string();

        let result = build_open_ai_body(
            &provider,
            &request(json!({
                "model": "cloud-sota",
                "messages": [{"role": "user", "content": "ambiguous policy"}],
                "plugins": [{"id": owned_id}, {"id": owned_id}]
            })),
        );

        assert!(
            matches!(result, Err(ProviderRequestError::InvalidOpenRouterPlugins)),
            "duplicate `{owned_id}` under `{model}` must fail closed"
        );
    }
}

fn registry(config: &FabricConfig) -> ProviderRegistry {
    let metrics = Arc::new(FabricMetrics::new(config));
    ProviderRegistry::new(
        &config.providers,
        Arc::new(ProviderEnvironment),
        metrics,
        crate::gateway::fabric::test_support::shared_http_client(),
    )
    .expect("provider registry")
}

#[tokio::test]
async fn admitted_lease_reports_the_configured_destination_model() {
    let config = config();
    let registry = registry(&config);
    let request = request(json!({
        "model": "cloud-sota",
        "messages": [{"role": "user", "content": "identify the destination"}]
    }));

    let outcome = registry
        .try_admit(
            "zai",
            &request,
            ReasoningEffort::Medium,
            RoutePriority::Normal,
            None,
            None,
            None,
        )
        .await
        .expect("provider admission");
    let ProviderAdmissionOutcome::Admitted(lease) = outcome else {
        panic!("provider must admit")
    };

    assert_eq!(lease.model(), config.providers["zai"].model);
}

#[tokio::test]
async fn adapter_incompatibility_is_an_admission_state_for_each_protocol() {
    let config = config();
    let registry = registry(&config);
    let anthropic_request = request(json!({
        "model": "cloud-sota",
        "messages": [{"role": "user", "content": "unsupported field"}],
        "logprobs": true
    }));
    let codex_request = request(json!({
        "model": "cloud-sota",
        "messages": [{"role": "user", "content": "two answers"}],
        "n": 2
    }));

    for (provider, request) in [("kimi", &anthropic_request), ("codex", &codex_request)] {
        let outcome = registry
            .try_admit(
                provider,
                request,
                ReasoningEffort::Medium,
                RoutePriority::Normal,
                None,
                None,
                None,
            )
            .await
            .expect("provider admission");
        assert!(
            matches!(
                outcome,
                ProviderAdmissionOutcome::Rejected(ProviderAdmissionState::Incompatible)
            ),
            "{provider} must report adapter incompatibility as an admission state"
        );
    }
}

#[test]
fn adapter_build_errors_distinguish_caller_incompatibility_from_gateway_failure() {
    assert!(matches!(
        classify_anthropic_build_error(anthropic::AnthropicAdapterError::Incompatible("fixture")),
        Ok(ProviderAdmissionOutcome::Rejected(
            ProviderAdmissionState::Incompatible
        ))
    ));
    assert!(matches!(
        classify_anthropic_build_error(anthropic::AnthropicAdapterError::Serialization),
        Err(ProviderRequestError::Anthropic)
    ));
    assert!(matches!(
        classify_codex_build_error(codex::CodexAdapterError::Incompatible),
        Ok(ProviderAdmissionOutcome::Rejected(
            ProviderAdmissionState::Incompatible
        ))
    ));
    assert!(matches!(
        classify_codex_build_error(codex::CodexAdapterError::Missing),
        Err(ProviderRequestError::Codex)
    ));
}

#[tokio::test]
async fn registry_in_flight_tracks_http_and_codex_leases_and_native_body_handles_null_max_tokens() {
    let config = config();
    let registry = registry(&config);
    assert_eq!(registry.in_flight("zai"), 0);
    assert_eq!(registry.in_flight("codex"), 0);
    assert_eq!(registry.in_flight("missing"), 0);

    let req = request(json!({
        "model": "auto-route",
        "messages": [{"role": "user", "content": "hello"}]
    }));
    let ProviderAdmissionOutcome::Admitted(http_lease) = registry
        .try_admit(
            "zai",
            &req,
            ReasoningEffort::Medium,
            RoutePriority::Normal,
            None,
            None,
            Some("ignored-beta"),
        )
        .await
        .expect("http admit")
    else {
        panic!("zai must admit");
    };
    assert_eq!(http_lease.protocol_label(), "open_ai");
    assert_eq!(registry.in_flight("zai"), 1);
    drop(http_lease);
    assert_eq!(registry.in_flight("zai"), 0);

    let ProviderAdmissionOutcome::Admitted(codex_lease) = registry
        .try_admit(
            "codex",
            &req,
            ReasoningEffort::Medium,
            RoutePriority::Normal,
            None,
            None,
            None,
        )
        .await
        .expect("codex admit")
    else {
        panic!("codex must admit");
    };
    assert_eq!(codex_lease.protocol_label(), "codex_cli");
    assert_eq!(registry.in_flight("codex"), 1);
    drop(codex_lease);
    assert_eq!(registry.in_flight("codex"), 0);

    let kimi = &config.providers["kimi"];
    let with_null = GatewayRequest::parse_for_protocol(
        br#"{"model":"auto","messages":[{"role":"user","content":"hi"}],"max_tokens":null}"#,
        InboundProtocol::AnthropicMessages,
    )
    .expect("native messages request");
    let built_null: Value = serde_json::from_slice(
        &build_anthropic_native_body(kimi, &with_null).expect("null max_tokens body"),
    )
    .expect("json");
    assert_eq!(built_null["max_tokens"], kimi.max_tokens.expect("default"));

    let with_explicit = GatewayRequest::parse_for_protocol(
        br#"{"model":"auto","messages":[{"role":"user","content":"hi"}],"max_tokens":128}"#,
        InboundProtocol::AnthropicMessages,
    )
    .expect("native messages request");
    let built_explicit: Value = serde_json::from_slice(
        &build_anthropic_native_body(kimi, &with_explicit).expect("explicit max_tokens body"),
    )
    .expect("json");
    assert_eq!(built_explicit["max_tokens"], 128);
}
