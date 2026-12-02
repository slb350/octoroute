use super::*;
use crate::gateway::fabric::{FabricRouteError, PrivacyDirective, RoutePrivacy};

const REPOSITORY_CONFIG: &str = include_str!("../../../../config.toml");
const LAPTOP_CONFIG: &str = include_str!("../../../../config.laptop.toml");

fn example() -> FabricConfig {
    FabricConfig::from_toml(REPOSITORY_CONFIG).expect("the repository v4 example must remain valid")
}

fn config_with(anchor: &str, replacement: &str) -> String {
    assert_eq!(
        REPOSITORY_CONFIG.matches(anchor).count(),
        1,
        "fixture anchor must appear exactly once in config.toml: {anchor:?}"
    );
    REPOSITORY_CONFIG.replace(anchor, replacement)
}

#[test]
fn repository_example_parses() {
    let config = example();
    assert_eq!(config.default_model, "auto-route");
    assert_eq!(config.local_pools["workers"].members.len(), 3);
    assert!(matches!(
        config.providers["kimi"].runtime,
        ProviderRuntimeConfig::Http {
            protocol: ProviderProtocol::Anthropic,
            ..
        }
    ));
    assert_eq!(
        config.providers["codex"].runtime.kind(),
        ProviderKind::CodexCli
    );
    assert_eq!(
        config.providers["codex-native"].runtime.kind(),
        ProviderKind::ExternalManaged
    );
    let ProviderRuntimeConfig::Http { endpoint, .. } = &config.providers["zai"].runtime else {
        panic!("z.ai is an HTTP provider");
    };
    assert_eq!(endpoint.path(), "/api/coding/paas/v4/");
    assert_eq!(config.providers["kimi"].quota.windows.len(), 1);
    assert_eq!(
        config.providers["kimi"].quota.windows[0].squeeze[0].before_reset_hours, 6.0,
        "squeeze steps must be sorted ascending by before_reset_hours"
    );
}

#[test]
fn local_only_narrows_auto_route_before_cloud_disclosure() {
    let config = example();
    let plan = config
        .route_plan("auto", true)
        .expect("the auto route has local targets");
    let targets = plan.flattened_targets();
    assert!(
        targets
            .iter()
            .all(|step| matches!(step, RouteTarget::LocalPool(_)))
    );
    assert_eq!(
        targets,
        vec![
            RouteTarget::LocalPool("workers".to_string()),
            RouteTarget::LocalPool("supervisor-local".to_string()),
        ]
    );
}

#[test]
fn local_only_route_declaration_filters_providers_without_the_header() {
    let mut config = example();
    let route = config.routes.get_mut("auto-route").expect("auto route");
    route.privacy = RoutePrivacy::LocalOnly;
    route.tiers.push(RouteTier {
        strategy: TierStrategy::Ordered,
        targets: vec![RouteTarget::Provider("openrouter".to_string())],
    });

    let plan = config
        .route_plan("auto-route", false)
        .expect("local targets remain");
    assert!(
        plan.flattened_targets()
            .iter()
            .all(|step| matches!(step, RouteTarget::LocalPool(_))),
        "a local-only route must not plan a provider step"
    );
}

#[test]
fn privacy_header_parsing_fails_closed() {
    use axum::http::{HeaderMap, HeaderValue};

    assert_eq!(
        PrivacyDirective::from_headers(&HeaderMap::new()).expect("absent header"),
        PrivacyDirective::None
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        "x-octoroute-privacy",
        HeaderValue::from_static("local-only"),
    );
    assert_eq!(
        PrivacyDirective::from_headers(&headers).expect("accepted value"),
        PrivacyDirective::LocalOnly
    );

    for rejected in [
        "local_only",
        "Local-Only",
        "",
        "cloud-only",
        "local-only, local-only",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-octoroute-privacy",
            HeaderValue::from_str(rejected).expect("header value"),
        );
        PrivacyDirective::from_headers(&headers)
            .expect_err(&format!("{rejected:?} must not be accepted"));
    }

    let mut headers = HeaderMap::new();
    headers.append(
        "x-octoroute-privacy",
        HeaderValue::from_static("local-only"),
    );
    headers.append(
        "x-octoroute-privacy",
        HeaderValue::from_static("local-only"),
    );
    PrivacyDirective::from_headers(&headers).expect_err("a repeated header must be rejected");
}

#[test]
fn cloud_only_route_rejects_local_only_header() {
    let config = example();
    assert_eq!(
        config
            .route_plan("cloud-sota", true)
            .expect_err("privacy is contradictory"),
        FabricRouteError::ContradictoryPrivacy
    );
}

#[test]
fn low_reasoning_is_a_supported_policy_value() {
    let input = config_with(
        "capabilities = [\"chat\", \"stream\", \"tools\", \"structured_output\", \"reasoning\"]\ndefault_reasoning_effort = \"medium\"",
        "capabilities = [\"chat\", \"stream\", \"tools\", \"structured_output\", \"reasoning\"]\ndefault_reasoning_effort = \"low\"",
    );
    let config = FabricConfig::from_toml(&input).expect("low must parse");
    assert_eq!(
        config.local_pools["workers"].default_reasoning_effort,
        ReasoningEffort::Low
    );
}

#[test]
fn malformed_v4_toml_does_not_echo_values() {
    let input = "config_version = 4\nsecret = \"do-not-echo\"\n[server\n";
    let error = FabricConfig::from_toml(input).expect_err("malformed TOML");
    assert!(!error.to_string().contains("do-not-echo"));
}

#[test]
fn route_rejects_returning_local_after_cloud_or_mixing_within_one_tier() {
    let cloud_then_local = config_with(
        "targets = [\"provider:kimi\", \"provider:zai\", \"provider:openrouter\"]",
        "targets = [\"provider:kimi\", \"pool:workers\"]",
    );
    let error = FabricConfig::from_toml(&cloud_then_local).expect_err("cloud-to-local is invalid");
    assert!(
        error
            .to_string()
            .contains("local pools must precede providers")
    );

    let mixed_tier = config_with(
        "targets = [\"pool:workers\", \"pool:supervisor-local\"]\n\n[[routing.routes.tiers]]\nstrategy = \"ordered\"\ntargets = [\"provider:kimi\", \"provider:zai\", \"provider:openrouter\"]",
        "targets = [\"pool:workers\", \"provider:kimi\"]",
    );
    let error = FabricConfig::from_toml(&mixed_tier).expect_err("mixed tier is invalid");
    assert!(error.to_string().contains("cannot mix"));
}

#[test]
fn http_provider_requires_exactly_one_credential_source() {
    let both = config_with(
        "api_key_env = \"KIMI_API_KEY\"",
        "api_key_env = \"KIMI_API_KEY\"\napi_key_command = [\"secret-tool\", \"lookup\", \"kimi\"]",
    );
    let error = FabricConfig::from_toml(&both).expect_err("two credential sources are invalid");
    assert!(error.to_string().contains("exactly one"));

    let neither = config_with("api_key_env = \"KIMI_API_KEY\"\n", "");
    let error = FabricConfig::from_toml(&neither).expect_err("no credential source is invalid");
    assert!(error.to_string().contains("exactly one"));
}

#[test]
fn http_provider_accepts_and_preserves_a_command_credential() {
    let input = config_with(
        "api_key_env = \"KIMI_API_KEY\"",
        "api_key_command = [\"secret-tool\", \"lookup\", \"kimi\"]",
    );
    let config = FabricConfig::from_toml(&input).expect("command credential is valid");
    let ProviderRuntimeConfig::Http { credential, .. } = &config.providers["kimi"].runtime else {
        panic!("Kimi is an HTTP provider");
    };
    let ProviderCredentialConfig::Command(command) = credential else {
        panic!("the command credential must be retained");
    };
    assert_eq!(command, &["secret-tool", "lookup", "kimi"]);
}

#[test]
fn anthropic_provider_requires_a_bounded_default_max_tokens() {
    let input = config_with("max_tokens = 200000\n", "");
    let error = FabricConfig::from_toml(&input).expect_err("Anthropic max_tokens is required");
    assert!(error.to_string().contains("max_tokens"));
}

#[test]
fn codex_and_external_managed_providers_reject_incompatible_fields() {
    let config = example();
    let ProviderRuntimeConfig::CodexCli { executable } = &config.providers["codex"].runtime else {
        panic!("codex is a CLI provider");
    };
    assert_eq!(executable, "codex");

    for forbidden in [
        "api_key_env = \"OPENAI_API_KEY\"",
        "endpoint = \"https://api.example.com/v1\"",
        "temperature = 0.2",
        "max_tokens = 1024",
        "profile = \"open_router_auto\"",
        "profile = \"opencode_go\"",
    ] {
        let input = config_with(
            "executable = \"codex\"",
            &format!("executable = \"codex\"\n{forbidden}"),
        );
        let error =
            FabricConfig::from_toml(&input).expect_err(&format!("Codex must reject `{forbidden}`"));
        assert!(error.to_string().contains("codex_cli"));
    }

    let bad_external = config_with(
        "kind = \"external_managed\"\nmodel = \"gpt-5.6-sol\"",
        "kind = \"external_managed\"\nmodel = \"gpt-5.6-sol\"\napi_key_env = \"OPENAI_API_KEY\"",
    );
    let error = FabricConfig::from_toml(&bad_external).expect_err("external_managed rejects key");
    assert!(error.to_string().contains("external_managed"));
}

#[test]
fn provider_readiness_windows_are_bounded() {
    let input = config_with(
        "timeout_ms = 1800000\nmax_tokens = 200000",
        "timeout_ms = 1800000\nreadiness_ttl_ms = 3600001\nmax_tokens = 200000",
    );
    let error = FabricConfig::from_toml(&input).expect_err("probe TTL exceeds its bound");
    assert!(error.to_string().contains("readiness_ttl_ms"));
}

#[test]
fn auto_is_reserved_for_the_default_route_alias() {
    let input = config_with(
        "model = \"auto-route\"\nprivacy = \"cloud_allowed\"",
        "model = \"auto\"\nprivacy = \"cloud_allowed\"",
    );
    let error = FabricConfig::from_toml(&input).expect_err("auto route must be rejected");
    assert!(error.to_string().contains("reserved"));
}

#[test]
fn route_targets_cannot_repeat() {
    let input = config_with(
        "targets = [\"provider:codex\", \"provider:openrouter\", \"provider:openai\"]",
        "targets = [\"provider:codex\", \"provider:codex\"]",
    );
    let error = FabricConfig::from_toml(&input).expect_err("duplicate target must be rejected");
    assert!(error.to_string().contains("duplicate target"));
}

#[test]
fn removed_provider_priority_is_rejected_instead_of_ignored() {
    let input = config_with(
        "name = \"kimi\"\nenabled = true",
        "name = \"kimi\"\nenabled = true\npriority = 10",
    );
    let error = FabricConfig::from_toml(&input).expect_err("provider priority is not a field");
    assert!(matches!(error, FabricConfigError::Parse { .. }));
}

#[test]
fn credential_command_argv_is_statically_bounded() {
    let oversized = "x".repeat(4097);
    let input = config_with(
        "api_key_env = \"KIMI_API_KEY\"",
        &format!("api_key_command = [\"{oversized}\"]"),
    );
    let error = FabricConfig::from_toml(&input).expect_err("oversized argv must be rejected");
    assert!(error.to_string().contains("4096"));
}

#[test]
fn upstream_deadlines_and_concurrency_are_statically_bounded() {
    let timeout = config_with(
        "default_max_output_tokens = 16384\ntimeout_ms = 1800000",
        "default_max_output_tokens = 16384\ntimeout_ms = 3600001",
    );
    let error = FabricConfig::from_toml(&timeout).expect_err("local timeout exceeds one hour");
    assert!(error.to_string().contains("timeout_ms"));

    let concurrency = config_with(
        "api_key_env = \"KIMI_API_KEY\"\nmax_in_flight = 2",
        "api_key_env = \"KIMI_API_KEY\"\nmax_in_flight = 10001",
    );
    let error =
        FabricConfig::from_toml(&concurrency).expect_err("provider concurrency exceeds bound");
    assert!(error.to_string().contains("max_in_flight"));
}

#[test]
fn only_config_version_4_is_accepted() {
    let wrong = config_with("config_version = 4", "config_version = 3");
    assert!(matches!(
        FabricConfig::from_toml(&wrong).expect_err("version 3 must be rejected"),
        FabricConfigError::UnsupportedVersion(3)
    ));

    let missing = config_with("config_version = 4\n", "");
    assert!(matches!(
        FabricConfig::from_toml(&missing).expect_err("an absent version must be rejected"),
        FabricConfigError::Parse { .. }
    ));
}

#[test]
fn laptop_profile_parses_and_stays_local() {
    let config =
        FabricConfig::from_toml(LAPTOP_CONFIG).expect("the laptop profile must remain valid");
    assert_eq!(config.default_model, "auto-route");
    assert!(
        config.server.host.is_loopback(),
        "the laptop profile binds loopback only"
    );
    assert_eq!(config.routes["worker"].privacy, RoutePrivacy::LocalOnly);
    let plan = config
        .route_plan("worker", true)
        .expect("the worker route has local targets");
    assert!(
        plan.flattened_targets()
            .iter()
            .all(|step| matches!(step, RouteTarget::LocalPool(_))),
        "the laptop worker route must not plan a provider step"
    );
}

#[test]
fn duplicate_step_errors_never_echo_the_raw_step() {
    let input = config_with(
        "targets = [\"provider:codex\", \"provider:openrouter\", \"provider:openai\"]",
        "targets = [\"provider:hunter2\\nleaked\", \"provider:hunter2\\nleaked\"]",
    );
    let error = FabricConfig::from_toml(&input).expect_err("an unparseable step is rejected");
    let rendered = error.to_string();
    assert!(!rendered.contains("hunter2"), "error echoed the raw step");
    assert!(!rendered.contains("leaked"), "error echoed the raw step");
    assert!(
        !rendered.contains('\n'),
        "error echoed a newline from config"
    );
}

#[test]
fn a_repeated_unknown_target_reports_the_unknown_reference() {
    let input = config_with(
        "targets = [\"provider:codex\", \"provider:openrouter\", \"provider:openai\"]",
        "targets = [\"provider:absent\", \"provider:absent\"]",
    );
    let error = FabricConfig::from_toml(&input).expect_err("an unknown provider is rejected");
    assert!(error.to_string().contains("unknown provider"));
}

#[test]
fn pool_provider_route_and_member_names_must_be_unique() {
    for (anchor, replacement, expected) in [
        (
            "name = \"supervisor-local\"",
            "name = \"workers\"",
            "duplicate pool",
        ),
        ("name = \"zai\"", "name = \"kimi\"", "duplicate provider"),
        (
            "model = \"local\"\nprivacy = \"local_only\"",
            "model = \"worker\"\nprivacy = \"local_only\"",
            "duplicate virtual model",
        ),
        (
            "name = \"worker-1\"",
            "name = \"worker-0\"",
            "duplicate member",
        ),
    ] {
        let input = config_with(anchor, replacement);
        let error =
            FabricConfig::from_toml(&input).expect_err(&format!("{expected} must be rejected"));
        assert!(
            error.to_string().contains(expected),
            "expected `{expected}`, got `{error}`"
        );
    }
}

#[test]
fn route_steps_must_reference_configured_targets() {
    let unknown_pool = config_with(
        "targets = [\"pool:workers\"]",
        "targets = [\"pool:absent\"]",
    );
    let error = FabricConfig::from_toml(&unknown_pool).expect_err("an unknown pool is rejected");
    assert!(error.to_string().contains("unknown local pool"));

    let unknown_provider = config_with(
        "targets = [\"provider:codex\", \"provider:openrouter\", \"provider:openai\"]",
        "targets = [\"provider:absent\"]",
    );
    let error =
        FabricConfig::from_toml(&unknown_provider).expect_err("an unknown provider is rejected");
    assert!(error.to_string().contains("unknown provider"));
}

#[test]
fn route_privacy_and_steps_must_agree() {
    let local_only_with_provider = config_with(
        "targets = [\"pool:workers\"]",
        "targets = [\"pool:workers\"]\n[[routing.routes.tiers]]\ntargets = [\"provider:openrouter\"]",
    );
    let error = FabricConfig::from_toml(&local_only_with_provider)
        .expect_err("a local_only route cannot name a provider");
    assert!(
        error
            .to_string()
            .contains("local_only routes cannot reference providers")
    );

    let cloud_only_with_pool = config_with(
        "targets = [\"provider:codex\", \"provider:openrouter\", \"provider:openai\"]",
        "targets = [\"pool:workers\"]",
    );
    let error = FabricConfig::from_toml(&cloud_only_with_pool)
        .expect_err("a cloud_only route cannot name a pool");
    assert!(
        error
            .to_string()
            .contains("cloud_only routes cannot reference local pools")
    );
}

#[test]
fn omitted_fallback_on_defaults_to_seven_triggers_without_unauthenticated() {
    let input = config_with(
        "model = \"worker\"\nprivacy = \"local_only\"\npin_policy = \"strict\"\npriority = \"normal\"\ndefault_reasoning_effort = \"medium\"\nfallback_on = [\"busy\", \"unhealthy\", \"context_overflow\", \"incompatible\", \"precommit_failure\"]",
        "model = \"worker\"\nprivacy = \"local_only\"\npin_policy = \"strict\"\npriority = \"normal\"\ndefault_reasoning_effort = \"medium\"",
    );
    let config = FabricConfig::from_toml(&input).expect("fallback_on is optional");
    let fallback_on = &config.routes["worker"].fallback_on;
    assert_eq!(
        *fallback_on,
        BTreeSet::from([
            FallbackTrigger::Busy,
            FallbackTrigger::Unhealthy,
            FallbackTrigger::ContextOverflow,
            FallbackTrigger::Incompatible,
            FallbackTrigger::RateLimited,
            FallbackTrigger::PrecommitFailure,
            FallbackTrigger::BudgetExhausted,
        ])
    );
    assert!(
        !fallback_on.contains(&FallbackTrigger::Unauthenticated),
        "`unauthenticated` must never be a default fallback trigger"
    );
}

#[test]
fn unauthenticated_is_an_accepted_configured_trigger() {
    let input = config_with(
        "model = \"worker\"\nprivacy = \"local_only\"\npin_policy = \"strict\"\npriority = \"normal\"\ndefault_reasoning_effort = \"medium\"\nfallback_on = [\"busy\", \"unhealthy\", \"context_overflow\", \"incompatible\", \"precommit_failure\"]",
        "model = \"worker\"\nprivacy = \"local_only\"\npin_policy = \"strict\"\npriority = \"normal\"\ndefault_reasoning_effort = \"medium\"\nfallback_on = [\"busy\", \"unauthenticated\"]",
    );
    let config = FabricConfig::from_toml(&input).expect("unauthenticated is a valid trigger");
    assert!(
        config.routes["worker"]
            .fallback_on
            .contains(&FallbackTrigger::Unauthenticated)
    );
}

#[test]
fn local_pool_deadlines_and_probe_modes_are_validated() {
    let token_count = config_with(
        "default_max_output_tokens = 16384\ntimeout_ms = 1800000",
        "default_max_output_tokens = 16384\ntimeout_ms = 1800000\ntoken_count_timeout_ms = 120001",
    );
    let error =
        FabricConfig::from_toml(&token_count).expect_err("the token-count deadline is bounded");
    assert!(error.to_string().contains("token_count_timeout_ms"));

    let first_byte = config_with(
        "default_max_output_tokens = 16384\ntimeout_ms = 1800000",
        "default_max_output_tokens = 16384\ntimeout_ms = 1800000\nfirst_byte_timeout_ms = 1800001",
    );
    let error = FabricConfig::from_toml(&first_byte)
        .expect_err("a first-byte deadline cannot exceed the total");
    assert!(error.to_string().contains("first_byte_timeout_ms"));

    let bad_exact = config_with(
        "probe_mode = \"llama_cpp\"\ncontext_admission = \"exact\"\nmodel = \"coding-worker-model\"",
        "probe_mode = \"strata\"\ncontext_admission = \"exact\"\nmodel = \"coding-worker-model\"",
    );
    let error = FabricConfig::from_toml(&bad_exact).expect_err("strata cannot use exact");
    assert!(error.to_string().contains("llama_cpp"));
}

#[test]
fn local_pool_output_budget_must_be_positive_and_leave_input_room() {
    for output_tokens in [0, 129_024] {
        let input = config_with(
            "context_safety_tokens = 2048\ndefault_max_output_tokens = 16384",
            &format!("context_safety_tokens = 2048\ndefault_max_output_tokens = {output_tokens}"),
        );
        let error = FabricConfig::from_toml(&input)
            .expect_err(&format!("output budget {output_tokens} must be rejected"));
        assert!(error.to_string().contains("default_max_output_tokens"));
    }
}

#[test]
fn scoped_clients_validate_allowed_routes_and_resource_groups_cross_reference() {
    let bad_route = config_with(
        "role = \"admin\"",
        "role = \"inference\"\nallowed_routes = [\"nonexistent\"]",
    );
    let error = FabricConfig::from_toml(&bad_route).expect_err("unknown allowed_route");
    assert!(error.to_string().contains("unknown virtual route"));

    let bad_group = config_with(
        "resource_group = \"supervisor-host\"",
        "resource_group = \"missing-host\"",
    );
    let error = FabricConfig::from_toml(&bad_group).expect_err("unknown resource_group");
    assert!(error.to_string().contains("unknown resource group"));

    let with_cidr = config_with(
        "trusted_local_cidrs = []",
        "trusted_local_cidrs = [\"100.64.0.0/10\"]",
    );
    let parsed = FabricConfig::from_toml(&with_cidr).expect("valid trusted_local_cidrs");
    assert!(
        parsed
            .local_ip_policy()
            .is_trusted("100.64.0.10".parse().expect("ip"))
    );
    assert_eq!(
        RouteTarget::LocalPool("workers".into()).key(),
        "pool:workers"
    );
    assert_eq!(RouteTarget::Provider("kimi".into()).key(), "provider:kimi");
    assert_eq!(parsed.local_pools["workers"].total_max_active_sessions(), 3);
    assert_eq!(ProviderProtocol::OpenAi.as_str(), "open_ai");
    assert_eq!(
        ProviderProtocol::OpenAiResponses.as_str(),
        "open_ai_responses"
    );
    assert_eq!(ProviderProtocol::Anthropic.as_str(), "anthropic");
    assert_eq!(RoutePrivacy::LocalOnly.as_str(), "local_only");
    assert_eq!(RoutePrivacy::CloudAllowed.as_str(), "cloud_allowed");
    assert_eq!(RoutePrivacy::CloudOnly.as_str(), "cloud_only");

    let opencode_http = config_with(
        "name = \"zai\"\nenabled = true",
        "name = \"zai\"\nenabled = true\nprofile = \"opencode_go\"",
    );
    let parsed = FabricConfig::from_toml(&opencode_http).expect("opencode_go valid on HTTP");
    assert_eq!(parsed.providers["zai"].profile, ProviderProfile::OpenCodeGo);
}

mod v4_2;
