//! Provider runtime unit tests that need no network or child process.

use super::ProviderAdmissionState;
use super::readiness::CachedReadiness;
use std::time::{Duration, Instant};

/// The readiness cache is what stops a readiness pass fanning out a
/// credentialed probe per caller, and its TTL boundary is exact: a verdict is
/// reusable strictly before the TTL elapses.
///
/// The boundary is not decoration. `readiness_ttl_ms = 0` means "probe every
/// pass", and a `<=` comparison turns that into "probe once, then reuse the
/// first answer for the life of the process" - the caching bug this test
/// exists to catch. Passing `now` in rather than reading the clock makes the
/// instant exactly at the boundary reachable.
#[test]
fn a_cached_verdict_expires_exactly_at_its_ttl() {
    let ttl = Duration::from_millis(30_000);
    let checked_at = Instant::now();
    let cached = CachedReadiness {
        checked_at: Some(checked_at),
        state: ProviderAdmissionState::Ready,
    };

    assert_eq!(
        cached.reusable(checked_at, ttl),
        Some(ProviderAdmissionState::Ready),
        "a verdict taken now is reusable"
    );
    assert_eq!(
        cached.reusable(checked_at + ttl - Duration::from_nanos(1), ttl),
        Some(ProviderAdmissionState::Ready),
        "a verdict is reusable up to the last instant before its TTL"
    );
    assert_eq!(
        cached.reusable(checked_at + ttl, ttl),
        None,
        "a verdict exactly as old as the TTL has expired"
    );
    assert_eq!(
        cached.reusable(checked_at + ttl + Duration::from_millis(1), ttl),
        None,
        "a verdict older than the TTL has expired"
    );
}

/// A zero TTL asks for a probe on every pass, including the first one after a
/// verdict was just recorded.
#[test]
fn a_zero_ttl_never_reuses_a_verdict() {
    let checked_at = Instant::now();
    let cached = CachedReadiness {
        checked_at: Some(checked_at),
        state: ProviderAdmissionState::Ready,
    };

    assert_eq!(cached.reusable(checked_at, Duration::ZERO), None);
}

/// The default cache has never been probed, so there is nothing to reuse - and
/// it must not be mistaken for a verdict taken at process start.
#[test]
fn an_unprobed_cache_has_no_verdict_to_reuse() {
    let cached = CachedReadiness::default();

    assert_eq!(
        cached.reusable(Instant::now(), Duration::from_secs(3600)),
        None
    );
    assert_eq!(cached.state, ProviderAdmissionState::Unavailable);
}

mod responses_defaults {
    use super::super::body::{ProviderRequestError, build_open_ai_responses_body};
    use super::super::{ProviderAdmissionOutcome, ProviderDispatch, ProviderRegistry};
    use crate::gateway::{
        env::Environment,
        fabric::{
            ProviderConfig, ProviderCredentialConfig, ProviderProfile, ProviderProtocol,
            ProviderRuntimeConfig, ReasoningEffort, metrics::FabricMetrics, queue::RoutePriority,
        },
        request::{GatewayRequest, InboundProtocol},
    };
    use reqwest::Url;
    use secrecy::SecretString;
    use serde_json::{Value, json};
    use std::{collections::BTreeMap, sync::Arc};

    #[derive(Debug, Clone, Copy)]
    struct ResponsesTestEnv;

    impl Environment for ResponsesTestEnv {
        fn get(&self, name: &str) -> Option<SecretString> {
            (name == "OPENAI_RESPONSES_KEY")
                .then(|| SecretString::from("responses-test-key".to_string()))
        }
    }

    fn responses_provider(
        reasoning_effort: Option<ReasoningEffort>,
        temperature: Option<f64>,
        max_tokens: Option<u32>,
    ) -> ProviderConfig {
        let mut config =
            crate::gateway::fabric::test_support::example_config().providers["zai"].clone();
        config.name = "openai-responses".to_string();
        config.model = "gpt-5.4".to_string();
        config.reasoning_effort = reasoning_effort;
        config.temperature = temperature;
        config.max_tokens = max_tokens;
        config.profile = ProviderProfile::Passthrough;
        config.runtime = ProviderRuntimeConfig::Http {
            endpoint: Url::parse("https://api.openai.com/v1").expect("valid URL"),
            protocol: ProviderProtocol::OpenAiResponses,
            credential: ProviderCredentialConfig::Environment("OPENAI_RESPONSES_KEY".to_string()),
        };
        config
    }

    fn responses_request(body: Value) -> GatewayRequest {
        GatewayRequest::parse_for_protocol(
            &serde_json::to_vec(&body).expect("request JSON"),
            InboundProtocol::OpenAiResponses,
        )
        .expect("responses request")
    }

    fn built_responses_body(config: &ProviderConfig, body: Value) -> Value {
        let bytes = build_open_ai_responses_body(config, &responses_request(body))
            .expect("responses provider body");
        serde_json::from_slice(&bytes).expect("responses JSON")
    }

    #[test]
    fn responses_defaults_apply_when_omitted_or_null_and_preserve_caller_controls() {
        let provider = responses_provider(Some(ReasoningEffort::High), Some(0.4), Some(2_048));

        let omitted = built_responses_body(
            &provider,
            json!({
                "model": "cloud-sota",
                "input": "hello"
            }),
        );
        assert_eq!(omitted["model"], "gpt-5.4");
        assert_eq!(omitted["reasoning"], json!({"effort": "high"}));
        assert_eq!(omitted["temperature"], 0.4);
        assert_eq!(omitted["max_output_tokens"], 2_048);

        let nulls = built_responses_body(
            &provider,
            json!({
                "model": "cloud-sota",
                "input": "hello",
                "reasoning": null,
                "temperature": null,
                "max_output_tokens": null
            }),
        );
        assert_eq!(nulls["reasoning"], json!({"effort": "high"}));
        assert_eq!(nulls["temperature"], 0.4);
        assert_eq!(nulls["max_output_tokens"], 2_048);

        let caller = built_responses_body(
            &provider,
            json!({
                "model": "cloud-sota",
                "input": "hello",
                "reasoning": {"effort": "low", "summary": "concise"},
                "temperature": 0.1,
                "max_output_tokens": 512
            }),
        );
        assert_eq!(
            caller["reasoning"],
            json!({"effort": "low", "summary": "concise"})
        );
        assert_eq!(caller["temperature"], 0.1);
        assert_eq!(caller["max_output_tokens"], 512);

        let unconfigured = responses_provider(None, None, None);
        let plain = built_responses_body(
            &unconfigured,
            json!({"model": "cloud-sota", "input": "hello"}),
        );
        assert!(plain.get("reasoning").is_none());
        assert!(plain.get("temperature").is_none());
        assert!(plain.get("max_output_tokens").is_none());
    }

    #[test]
    fn responses_non_finite_temperature_fails_serialization() {
        let provider = responses_provider(None, Some(f64::NAN), None);
        let result = build_open_ai_responses_body(
            &provider,
            &responses_request(json!({"model": "cloud-sota", "input": "hello"})),
        );
        assert!(matches!(result, Err(ProviderRequestError::Serialization)));
    }

    #[tokio::test]
    async fn responses_registry_admission_applies_provider_defaults() {
        let mut fabric_config = crate::gateway::fabric::test_support::example_config();
        let provider = responses_provider(Some(ReasoningEffort::Medium), Some(0.5), Some(1_024));
        fabric_config.providers = BTreeMap::from([(provider.name.clone(), provider)]);
        let metrics = Arc::new(FabricMetrics::new(&fabric_config));
        let registry = ProviderRegistry::new(
            &fabric_config.providers,
            Arc::new(ResponsesTestEnv),
            metrics,
            crate::gateway::fabric::test_support::shared_http_client(),
        )
        .expect("provider registry");

        let req = responses_request(json!({
            "model": "cloud-sota",
            "input": "hello"
        }));
        let ProviderAdmissionOutcome::Admitted(lease) = registry
            .try_admit(
                "openai-responses",
                &req,
                ReasoningEffort::Low,
                RoutePriority::Normal,
                None,
                None,
                Some("ignored-beta"),
            )
            .await
            .expect("responses admit")
        else {
            panic!("openai-responses must admit");
        };

        let (ProviderDispatch::Http(dispatch), _, _) = lease.into_transport_parts() else {
            panic!("expected HTTP dispatch");
        };
        assert!(dispatch.anthropic_beta.is_none());
        let body: Value = serde_json::from_slice(&dispatch.body).expect("dispatched JSON");
        assert_eq!(body["model"], "gpt-5.4");
        assert_eq!(body["reasoning"], json!({"effort": "medium"}));
        assert_eq!(body["temperature"], 0.5);
        assert_eq!(body["max_output_tokens"], 1_024);
    }
}

mod openrouter_cost_tier {
    use super::super::body::build_open_ai_body;
    use crate::gateway::{
        fabric::{
            OpenRouterCostTier, ProviderConfig, ProviderCredentialConfig, ProviderProfile,
            ProviderProtocol, ProviderRuntimeConfig,
        },
        request::{GatewayRequest, InboundProtocol},
    };
    use reqwest::Url;
    use serde_json::{Value, json};

    fn openrouter_provider(cost_tier: Option<OpenRouterCostTier>, model: &str) -> ProviderConfig {
        let mut config =
            crate::gateway::fabric::test_support::example_config().providers["openrouter"].clone();
        config.profile = ProviderProfile::OpenRouterAuto;
        config.cost_tier = cost_tier;
        config.model = model.to_string();
        config.runtime = ProviderRuntimeConfig::Http {
            endpoint: Url::parse("https://openrouter.ai/api/v1").expect("valid URL"),
            protocol: ProviderProtocol::OpenAi,
            credential: ProviderCredentialConfig::Environment("OPENROUTER_API_KEY".to_string()),
        };
        config
    }

    fn chat_request(body: Value) -> GatewayRequest {
        GatewayRequest::parse_for_protocol(
            &serde_json::to_vec(&body).expect("request JSON"),
            InboundProtocol::ChatCompletions,
        )
        .expect("chat request")
    }

    fn built_plugins(provider: &ProviderConfig, req: &GatewayRequest) -> Vec<Value> {
        let bytes = build_open_ai_body(provider, req).expect("openrouter body");
        let built: Value = serde_json::from_slice(&bytes).expect("openrouter JSON");
        built["plugins"].as_array().expect("plugins array").clone()
    }

    #[test]
    fn openrouter_auto_defaults_cost_tier_to_low_and_honors_configured_tier() {
        let req = chat_request(json!({
            "model": "auto-route",
            "messages": [{"role": "user", "content": "hi"}],
            "plugins": [{"id": "auto-router", "cost_tier": "max", "allowed_models": ["foo"]}]
        }));

        for (configured, expected) in [
            (None, "low"),
            (Some(OpenRouterCostTier::Medium), "medium"),
            (Some(OpenRouterCostTier::High), "high"),
            (Some(OpenRouterCostTier::Max), "max"),
        ] {
            let provider = openrouter_provider(configured, "openrouter/auto");
            assert_eq!(
                built_plugins(&provider, &req),
                vec![json!({"id": "auto-router", "cost_tier": expected})],
                "configured={configured:?}"
            );
        }
    }

    /// Each Auto Router slug reads per-request settings only from its own
    /// plugin id: `openrouter/auto-beta` answers to `auto-beta-router`, while
    /// `openrouter/auto` and `openrouter/auto-code` answer to `auto-router`
    /// (Auto Router guide, 2026-12-12; `AutoBetaRouterPlugin`/`AutoRouterPlugin`
    /// in the OpenAPI spec pin the ids). Writing the server policy under an id
    /// the configured model ignores leaves the request on the router's default,
    /// more expensive policy with no error anywhere.
    #[test]
    fn openrouter_auto_writes_the_policy_under_the_plugin_id_the_model_reads() {
        let plain = chat_request(json!({
            "model": "auto-route",
            "messages": [{"role": "user", "content": "hi"}]
        }));
        for (model, plugin_id) in [
            ("openrouter/auto", "auto-router"),
            ("openrouter/auto-code", "auto-router"),
            ("openrouter/auto-beta", "auto-beta-router"),
        ] {
            let provider = openrouter_provider(Some(OpenRouterCostTier::Low), model);
            assert_eq!(
                built_plugins(&provider, &plain),
                vec![json!({"id": plugin_id, "cost_tier": "low"})],
                "model={model}"
            );
        }
    }

    /// A client entry under the slug's own plugin id steers that slug, so the
    /// profile owns it exactly as it owns the `auto-router` entry: the server
    /// cost tier overwrites the client value and the steering fields drop.
    #[test]
    fn openrouter_auto_overwrites_client_steering_on_the_beta_plugin_entry() {
        let req = chat_request(json!({
            "model": "auto-route",
            "messages": [{"role": "user", "content": "hi"}],
            "plugins": [{
                "id": "auto-beta-router",
                "cost_tier": "high",
                "allowed_models": ["foo"],
                "excluded_models": ["bar"],
                "cost_quality_tradeoff": 3,
                "enabled": false
            }]
        }));
        let provider = openrouter_provider(Some(OpenRouterCostTier::Low), "openrouter/auto-beta");
        assert_eq!(
            built_plugins(&provider, &req),
            vec![json!({"id": "auto-beta-router", "cost_tier": "low"})]
        );
    }

    /// Entries under the plugin id of another slug are documented to be
    /// "accepted but silently ignored", so they are preserved like any other
    /// unknown plugin field - including duplicates, which cannot make the
    /// server policy ambiguous the way duplicates of the owned id can.
    #[test]
    fn openrouter_auto_preserves_inert_entries_of_the_other_slug_for_the_beta_model() {
        let req = chat_request(json!({
            "model": "auto-route",
            "messages": [{"role": "user", "content": "hi"}],
            "plugins": [
                {"id": "auto-router", "cost_tier": "high"},
                {"id": "auto-router", "cost_tier": "max", "allowed_models": ["foo"]}
            ]
        }));
        let provider = openrouter_provider(Some(OpenRouterCostTier::Low), "openrouter/auto-beta");
        assert_eq!(
            built_plugins(&provider, &req),
            vec![
                json!({"id": "auto-router", "cost_tier": "high"}),
                json!({"id": "auto-router", "cost_tier": "max", "allowed_models": ["foo"]}),
                json!({"id": "auto-beta-router", "cost_tier": "low"})
            ]
        );
    }

    /// `jev-router` (alias `decisions-router`) is the engine behind the Auto
    /// Router, and its request-level `cost_tier` is documented to take
    /// precedence over the `auto-router` entry's (Auto Code guide) and to
    /// "replace the shared routing policy with that tier" (`JevRouterPlugin`
    /// in the OpenAPI spec). Its `models` list, the `allowed_models` alias
    /// "matching the auto-router field name", and `excluded_models` narrow the
    /// router's candidates exactly as the steering fields stripped from the
    /// `auto-router` entry do (Jev Router guide, 2026-12-13). Forwarding any of
    /// them would let a client override the server-owned policy through the
    /// alias, so they are removed while the plugin's other fields stay
    /// preserved like every other unknown plugin field.
    #[test]
    fn openrouter_auto_removes_the_documented_jev_router_policy_overrides() {
        let req = chat_request(json!({
            "model": "auto-route",
            "messages": [{"role": "user", "content": "hi"}],
            "plugins": [
                {
                    "id": "jev-router",
                    "cost_tier": "high",
                    "models": ["foo"],
                    "allowed_models": ["bar"],
                    "excluded_models": ["baz"],
                    "unknown": 1
                },
                {"id": "decisions-router", "cost_tier": "low", "models": ["foo"]}
            ]
        }));
        let provider = openrouter_provider(Some(OpenRouterCostTier::Low), "openrouter/auto");
        assert_eq!(
            built_plugins(&provider, &req),
            vec![
                json!({"id": "jev-router", "unknown": 1}),
                json!({"id": "decisions-router"}),
                json!({"id": "auto-router", "cost_tier": "low"})
            ]
        );
    }
}

mod anthropic_beta_dispatch {
    use super::super::{ProviderAdmissionOutcome, ProviderDispatch, ProviderRegistry};
    use crate::gateway::{
        env::Environment,
        fabric::{
            ProviderConfig, ProviderCredentialConfig, ProviderProfile, ProviderProtocol,
            ProviderRuntimeConfig, ReasoningEffort, metrics::FabricMetrics, queue::RoutePriority,
        },
        request::{GatewayRequest, InboundProtocol},
    };
    use reqwest::Url;
    use secrecy::SecretString;
    use serde_json::json;
    use std::{collections::BTreeMap, sync::Arc};

    struct TestEnv;
    impl Environment for TestEnv {
        fn get(&self, name: &str) -> Option<SecretString> {
            matches!(name, "KIMI_KEY" | "ZAI_KEY")
                .then(|| SecretString::from("test-key".to_string()))
        }
    }

    fn http_provider(name: &str, protocol: ProviderProtocol, key_env: &str) -> ProviderConfig {
        let mut cfg =
            crate::gateway::fabric::test_support::example_config().providers["kimi"].clone();
        cfg.name = name.to_string();
        cfg.profile = ProviderProfile::Passthrough;
        cfg.runtime = ProviderRuntimeConfig::Http {
            endpoint: Url::parse("https://example.invalid/v1").expect("url"),
            protocol,
            credential: ProviderCredentialConfig::Environment(key_env.to_string()),
        };
        cfg
    }

    #[tokio::test]
    async fn anthropic_beta_only_carries_for_native_anthropic_passthrough() {
        let mut fabric_config = crate::gateway::fabric::test_support::example_config();
        fabric_config.providers = BTreeMap::from([
            (
                "kimi".to_string(),
                http_provider("kimi", ProviderProtocol::Anthropic, "KIMI_KEY"),
            ),
            (
                "zai".to_string(),
                http_provider("zai", ProviderProtocol::OpenAi, "ZAI_KEY"),
            ),
        ]);
        let metrics = Arc::new(FabricMetrics::new(&fabric_config));
        let registry = ProviderRegistry::new(
            &fabric_config.providers,
            Arc::new(TestEnv),
            metrics,
            crate::gateway::fabric::test_support::shared_http_client(),
        )
        .expect("registry");

        let msg_req = GatewayRequest::parse_for_protocol(
            &serde_json::to_vec(&json!({
                "model": "anthropic-direct",
                "max_tokens": 128,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .expect("json"),
            InboundProtocol::AnthropicMessages,
        )
        .expect("messages req");
        let ProviderAdmissionOutcome::Admitted(native_lease) = registry
            .try_admit(
                "kimi",
                &msg_req,
                ReasoningEffort::Medium,
                RoutePriority::Normal,
                None,
                None,
                Some("beta-1,beta-2"),
            )
            .await
            .expect("native admit")
        else {
            panic!("kimi native admit");
        };
        let (ProviderDispatch::Http(native_dispatch), _, _) = native_lease.into_transport_parts()
        else {
            panic!("http dispatch");
        };
        assert_eq!(
            native_dispatch.anthropic_beta.as_deref(),
            Some("beta-1,beta-2")
        );

        let chat_req = GatewayRequest::parse_for_protocol(
            &serde_json::to_vec(&json!({
                "model": "anthropic-direct",
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .expect("json"),
            InboundProtocol::ChatCompletions,
        )
        .expect("chat req");

        for provider in ["kimi", "zai"] {
            let ProviderAdmissionOutcome::Admitted(lease) = registry
                .try_admit(
                    provider,
                    &chat_req,
                    ReasoningEffort::Medium,
                    RoutePriority::Normal,
                    None,
                    None,
                    Some("should-drop"),
                )
                .await
                .expect("chat admit")
            else {
                panic!("{provider} chat admit");
            };
            let (ProviderDispatch::Http(dispatch), _, _) = lease.into_transport_parts() else {
                panic!("http dispatch");
            };
            assert!(
                dispatch.anthropic_beta.is_none(),
                "{provider} must not forward anthropic-beta for chat completions"
            );
        }
    }
}
