use super::*;
use crate::gateway::fabric::{LocalPool, LocalPoolBuildError, OpenRouterCostTier};

#[test]
fn local_pool_capabilities_accept_messages_alone_or_with_chat_and_reject_neither() {
    let messages_only = config_with(
        "capabilities = [\"chat\", \"stream\", \"tools\", \"structured_output\", \"reasoning\"]",
        "capabilities = [\"messages\"]",
    );
    let parsed =
        FabricConfig::from_toml(&messages_only).expect("messages capability alone is valid");
    assert!(
        parsed.local_pools["workers"]
            .capabilities
            .contains(&LocalCapability::Messages)
    );

    let both = config_with(
        "capabilities = [\"chat\", \"stream\", \"tools\", \"structured_output\", \"reasoning\"]",
        "capabilities = [\"chat\", \"messages\", \"stream\"]",
    );
    let parsed = FabricConfig::from_toml(&both).expect("chat + messages capabilities are valid");
    assert!(
        parsed.local_pools["workers"]
            .capabilities
            .contains(&LocalCapability::Chat)
    );
    assert!(
        parsed.local_pools["workers"]
            .capabilities
            .contains(&LocalCapability::Messages)
    );

    let neither = config_with(
        "capabilities = [\"chat\", \"stream\", \"tools\", \"structured_output\", \"reasoning\"]",
        "capabilities = [\"stream\"]",
    );
    let error =
        FabricConfig::from_toml(&neither).expect_err("neither chat nor messages must be rejected");
    assert!(
        error
            .to_string()
            .contains("must include `chat` or `messages`"),
        "unexpected error: {error}"
    );
}

#[test]
fn openrouter_cost_tier_is_accepted_only_with_open_router_auto_profile() {
    for (raw_tier, expected_tier, expected_str) in [
        ("low", OpenRouterCostTier::Low, "low"),
        ("medium", OpenRouterCostTier::Medium, "medium"),
        ("high", OpenRouterCostTier::High, "high"),
        ("max", OpenRouterCostTier::Max, "max"),
    ] {
        assert_eq!(expected_tier.as_str(), expected_str);
        let input = config_with(
            "profile = \"open_router_auto\"",
            &format!("profile = \"open_router_auto\"\ncost_tier = \"{raw_tier}\""),
        );
        let parsed =
            FabricConfig::from_toml(&input).expect("cost_tier valid with open_router_auto");
        assert_eq!(
            parsed.providers["openrouter"].cost_tier,
            Some(expected_tier)
        );
    }

    let baseline = example();
    assert_eq!(baseline.providers["openrouter"].cost_tier, None);

    let http_without_auto = config_with(
        "name = \"zai\"\nenabled = true",
        "name = \"zai\"\nenabled = true\ncost_tier = \"low\"",
    );
    let err = FabricConfig::from_toml(&http_without_auto)
        .expect_err("HTTP without open_router_auto must reject cost_tier");
    assert!(
        err.to_string()
            .contains("cost_tier is accepted only when profile = `open_router_auto`")
    );

    let http_opencode = config_with(
        "name = \"zai\"\nenabled = true",
        "name = \"zai\"\nenabled = true\nprofile = \"opencode_go\"\ncost_tier = \"medium\"",
    );
    let err =
        FabricConfig::from_toml(&http_opencode).expect_err("opencode_go must reject cost_tier");
    assert!(
        err.to_string()
            .contains("cost_tier is accepted only when profile = `open_router_auto`")
    );

    let codex_with_tier = config_with(
        "executable = \"codex\"",
        "executable = \"codex\"\ncost_tier = \"high\"",
    );
    let err =
        FabricConfig::from_toml(&codex_with_tier).expect_err("codex_cli must reject cost_tier");
    assert!(
        err.to_string()
            .contains("cost_tier is accepted only when profile = `open_router_auto`")
    );

    let external_with_tier = config_with(
        "kind = \"external_managed\"\nmodel = \"gpt-5.6-sol\"",
        "kind = \"external_managed\"\nmodel = \"gpt-5.6-sol\"\ncost_tier = \"max\"",
    );
    let err = FabricConfig::from_toml(&external_with_tier)
        .expect_err("external_managed must reject cost_tier");
    assert!(
        err.to_string()
            .contains("cost_tier is accepted only when profile = `open_router_auto`")
    );
}

#[test]
fn probe_mode_uses_generic_status_and_local_pool_aliases_compile() {
    assert!(!LocalProbeMode::LlamaCpp.uses_generic_status());
    assert!(LocalProbeMode::Strata.uses_generic_status());
    assert!(LocalProbeMode::Omlx.uses_generic_status());
    assert!(!LocalProbeMode::OpenAiCompatible.uses_generic_status());

    let _: Option<LocalPool> = None;
    let _: Option<LocalPoolBuildError> = None;
}

#[test]
fn total_max_active_sessions_ignores_disabled_members_and_zero_member_cap_is_rejected() {
    let mut cfg = example();
    let workers = cfg.local_pools.get_mut("workers").expect("workers");
    assert_eq!(workers.members.len(), 3);
    workers.members[0].max_active_sessions = 4;
    workers.members[1].max_active_sessions = 3;
    workers.members[1].enabled = false;
    workers.members[2].max_active_sessions = 2;
    assert_eq!(workers.total_max_active_sessions(), 6);

    let zero_sessions = config_with(
        "base_url = \"http://192.168.1.20:8000\"\nmax_in_flight = 1\nmax_active_sessions = 1",
        "base_url = \"http://192.168.1.20:8000\"\nmax_in_flight = 1\nmax_active_sessions = 0",
    );
    let err = FabricConfig::from_toml(&zero_sessions)
        .expect_err("members.max_active_sessions = 0 must be rejected");
    assert!(
        err.to_string()
            .contains("fabric.local_pools.members.max_active_sessions"),
        "unexpected error: {err}"
    );
}
