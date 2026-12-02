//! Unit tests for quota hysteresis, squeeze curves, staleness, payload validation, and `quota_command`.

use super::quota::{
    BudgetDecision, QuotaPushPayload, QuotaPushWindow, evaluate_provider_budget,
    parse_quota_payload, run_quota_command,
};
use super::{
    ProviderConfig, ProviderProfile, ProviderQuotaConfig, ProviderRuntimeConfig, QuotaSqueezeStep,
    QuotaStalePolicy, QuotaWindowConfig,
    codex::ChildEnvironment,
    state::{QuotaWindowRecord, StateStore},
};

fn provider_with_weekly(on_stale: QuotaStalePolicy) -> ProviderConfig {
    ProviderConfig {
        name: "kimi".to_string(),
        enabled: true,
        runtime: ProviderRuntimeConfig::ExternalManaged,
        model: "k3".to_string(),
        max_in_flight: 2,
        max_active_sessions: 2,
        timeout_ms: 60_000,
        first_byte_timeout_ms: None,
        queue_timeout_ms: 0,
        max_queue_depth: 16,
        readiness_ttl_ms: 30_000,
        readiness_timeout_ms: 30_000,
        reasoning_effort: None,
        temperature: None,
        max_tokens: None,
        profile: ProviderProfile::Passthrough,
        cost_tier: None,
        quota: ProviderQuotaConfig {
            command: None,
            poll_interval_s: 300,
            stale_after_s: 1_800,
            on_stale,
            windows: vec![QuotaWindowConfig {
                name: "weekly".to_string(),
                admit_cap_pct: 65.0,
                hard_cap_pct: 75.0,
                squeeze: vec![
                    QuotaSqueezeStep {
                        before_reset_hours: 6.0,
                        admit_cap_pct: 92.0,
                        hard_cap_pct: 98.0,
                    },
                    QuotaSqueezeStep {
                        before_reset_hours: 24.0,
                        admit_cap_pct: 80.0,
                        hard_cap_pct: 90.0,
                    },
                ],
            }],
        },
    }
}

#[test]
fn hysteresis_blocks_new_admissions_at_admit_cap_while_allowing_pinned_turns_to_hard_cap() {
    let now = 1_800_000_000;
    let cfg = provider_with_weekly(QuotaStalePolicy::FailOpen);
    let obs = vec![QuotaWindowRecord {
        provider: "kimi".to_string(),
        window_name: "weekly".to_string(),
        used_pct: 70.0,
        resets_at: Some(now + 72 * 3_600),
        observed_at: now - 60,
        source: "push".to_string(),
    }];

    let status = evaluate_provider_budget(&cfg, &obs, None, None, now);
    assert_eq!(
        status.new_admission,
        BudgetDecision::BudgetExhausted {
            reset_at: Some(now + 72 * 3_600)
        }
    );
    assert_eq!(status.pinned_turn, BudgetDecision::Allowed);

    // Multi-window blocking uses the latest reset per tier (admit vs hard).
    let mut two = cfg.clone();
    two.quota.windows.push(QuotaWindowConfig {
        name: "five_hour".to_string(),
        admit_cap_pct: 50.0,
        hard_cap_pct: 90.0,
        squeeze: Vec::new(),
    });
    let multi_obs = vec![
        QuotaWindowRecord {
            provider: "kimi".to_string(),
            window_name: "weekly".to_string(),
            used_pct: 80.0,
            resets_at: Some(now + 48 * 3_600),
            observed_at: now - 10,
            source: "push".to_string(),
        },
        QuotaWindowRecord {
            provider: "kimi".to_string(),
            window_name: "five_hour".to_string(),
            used_pct: 60.0,
            resets_at: Some(now + 2 * 3_600),
            observed_at: now - 10,
            source: "push".to_string(),
        },
    ];
    let multi = evaluate_provider_budget(&two, &multi_obs, None, None, now);
    assert_eq!(
        multi.new_admission,
        BudgetDecision::BudgetExhausted {
            reset_at: Some(now + 48 * 3_600)
        }
    );
    assert_eq!(
        multi.pinned_turn,
        BudgetDecision::BudgetExhausted {
            reset_at: Some(now + 48 * 3_600)
        }
    );
}

#[test]
fn squeeze_curve_relaxes_caps_automatically_before_reset() {
    let now = 1_800_000_000;
    let cfg = provider_with_weekly(QuotaStalePolicy::FailOpen);
    // 4 hours until reset triggers the 6h squeeze step (92% admit / 98% hard).
    let obs = vec![QuotaWindowRecord {
        provider: "kimi".to_string(),
        window_name: "weekly".to_string(),
        used_pct: 85.0,
        resets_at: Some(now + 4 * 3_600),
        observed_at: now - 30,
        source: "push".to_string(),
    }];

    let status = evaluate_provider_budget(&cfg, &obs, None, None, now);
    assert_eq!(status.new_admission, BudgetDecision::Allowed);
    assert!(status.windows[0].squeeze_active);
    assert!((status.windows[0].admit_cap_pct - 92.0).abs() < f64::EPSILON);
}

#[test]
fn stale_policy_distinguishes_fail_open_from_fail_closed() {
    let now = 1_800_000_000;
    let fail_open = evaluate_provider_budget(
        &provider_with_weekly(QuotaStalePolicy::FailOpen),
        &[],
        None,
        None,
        now,
    );
    assert!(fail_open.any_stale);
    assert_eq!(fail_open.new_admission, BudgetDecision::Allowed);

    let fail_closed = evaluate_provider_budget(
        &provider_with_weekly(QuotaStalePolicy::FailClosed),
        &[],
        None,
        None,
        now,
    );
    assert!(fail_closed.any_stale);
    assert!(matches!(
        fail_closed.new_admission,
        BudgetDecision::BudgetExhausted { .. }
    ));
}

#[test]
fn parse_quota_payload_rejects_duplicate_windows_and_invalid_source() {
    let dup = QuotaPushPayload {
        windows: vec![
            QuotaPushWindow {
                name: "weekly".to_string(),
                used_pct: 10.0,
                resets_at: None,
            },
            QuotaPushWindow {
                name: "weekly".to_string(),
                used_pct: 80.0,
                resets_at: None,
            },
        ],
        source: None,
    };
    assert!(parse_quota_payload("kimi", &dup, "push", 1_800_000_000).is_err());

    let bad_source = QuotaPushPayload {
        windows: vec![QuotaPushWindow {
            name: "weekly".to_string(),
            used_pct: 10.0,
            resets_at: None,
        }],
        source: Some("bad source with space".to_string()),
    };
    assert!(parse_quota_payload("kimi", &bad_source, "push", 1_800_000_000).is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn quota_command_executes_sandboxed_and_persists_windows() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let script = super::test_support::write_executable_fixture(
        dir.path(),
        "quota-kimi.sh",
        "#!/bin/sh\nprintf '%s' '{\"windows\":[{\"name\":\"weekly\",\"used_pct\":51.5,\"resets_at\":\"2026-12-06T00:00:00Z\"}]}'\n",
    );
    let store = StateStore::in_memory().expect("memory store");
    let count = run_quota_command(
        "kimi",
        &[script.display().to_string()],
        &ChildEnvironment::current(),
        &store,
    )
    .await
    .expect("quota command succeeds");
    assert_eq!(count, 1);

    let rows = store.provider_quota_windows("kimi").expect("stored");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].window_name, "weekly");
    assert!((rows[0].used_pct - 51.5).abs() < f64::EPSILON);
    assert_eq!(rows[0].source, "quota_command");

    // Boundary: exact 16 KiB stdout succeeds while 16 KiB + 1 byte is rejected.
    let prefix = r#"{"windows":[{"name":"weekly","used_pct":12.0}]}"#;
    let exact_pad = 16_384 - prefix.len();
    let exact_script = super::test_support::write_executable_fixture(
        dir.path(),
        "quota-exact.sh",
        &format!("#!/bin/sh\nprintf '%s' '{prefix}'\nprintf '%*s' {exact_pad} ''\n"),
    );
    assert_eq!(
        run_quota_command(
            "kimi",
            &[exact_script.display().to_string()],
            &ChildEnvironment::current(),
            &store,
        )
        .await,
        Ok(1)
    );
    let over_script = super::test_support::write_executable_fixture(
        dir.path(),
        "quota-over.sh",
        &format!(
            "#!/bin/sh\nprintf '%s' '{prefix}'\nprintf '%*s' {} ''\n",
            exact_pad + 1
        ),
    );
    assert!(
        run_quota_command(
            "kimi",
            &[over_script.display().to_string()],
            &ChildEnvironment::current(),
            &store,
        )
        .await
        .is_err()
    );
}

#[test]
fn quota_staleness_overrides_urgency_and_extra_windows_follow_exact_boundaries() {
    use super::quota::evaluate_provider_decision;
    use super::state::OverrideRecord;

    let now = 1_800_000_000;
    let cfg = provider_with_weekly(QuotaStalePolicy::FailOpen);
    let stale_limit = cfg.quota.stale_after_s as i64;

    // Exact stale boundary is still fresh; one second past is stale; expired reset is stale.
    let at_boundary = vec![QuotaWindowRecord {
        provider: "kimi".to_string(),
        window_name: "weekly".to_string(),
        used_pct: 40.0,
        resets_at: Some(now + 72 * 3_600),
        observed_at: now - stale_limit,
        source: "push".to_string(),
    }];
    let fresh = evaluate_provider_budget(&cfg, &at_boundary, None, None, now);
    assert!(!fresh.any_stale);
    assert_eq!(fresh.windows[0].headroom_pct, Some(25.0));

    let past_boundary = vec![QuotaWindowRecord {
        observed_at: now - stale_limit - 1,
        ..at_boundary[0].clone()
    }];
    assert!(evaluate_provider_budget(&cfg, &past_boundary, None, None, now).any_stale);

    let reset_now = vec![QuotaWindowRecord {
        observed_at: now - 10,
        resets_at: Some(now),
        ..at_boundary[0].clone()
    }];
    let reset_status = evaluate_provider_budget(&cfg, &reset_now, None, None, now);
    assert!(reset_status.any_stale);
    assert!(!reset_status.windows[0].squeeze_active);

    // Override raising admit_cap above hard_cap lifts hard_cap; lowering admit_cap keeps hard_cap.
    let ov_raise = OverrideRecord {
        provider: "kimi".to_string(),
        admit_cap_pct: Some(85.0),
        hard_cap_pct: None,
        drained: false,
        reason: "burst".to_string(),
        updated_at: now - 10,
        expires_at: now + 3_600,
    };
    let raised = evaluate_provider_budget(&cfg, &at_boundary, None, Some(ov_raise.clone()), now);
    assert_eq!(raised.windows[0].hard_cap_pct, 85.0);
    let ov_lower = OverrideRecord {
        admit_cap_pct: Some(70.0),
        ..ov_raise
    };
    let kept = evaluate_provider_budget(&cfg, &at_boundary, None, Some(ov_lower), now);
    assert_eq!(kept.windows[0].hard_cap_pct, 75.0);

    // Soonest-reset urgency picks max(headroom / remaining_hours) and falls back cleanly.
    let mut two = cfg.clone();
    two.quota.windows.push(QuotaWindowConfig {
        name: "five_hour".to_string(),
        admit_cap_pct: 50.0,
        hard_cap_pct: 80.0,
        squeeze: Vec::new(),
    });
    let urgency_obs = vec![
        QuotaWindowRecord {
            provider: "kimi".to_string(),
            window_name: "weekly".to_string(),
            used_pct: 15.0,
            resets_at: Some(now + 10 * 3_600),
            observed_at: now - 10,
            source: "push".to_string(),
        },
        QuotaWindowRecord {
            provider: "kimi".to_string(),
            window_name: "five_hour".to_string(),
            used_pct: 30.0,
            resets_at: Some(now + 2 * 3_600),
            observed_at: now - 10,
            source: "push".to_string(),
        },
    ];
    let decision = evaluate_provider_decision(&two, &urgency_obs, None, None, now);
    // weekly: headroom 50 / 10h = 5.0; five_hour: headroom 20 / 2h = 10.0 -> max is 10.0.
    assert!((decision.soonest_reset_score - 10.0).abs() < 1e-6);

    let no_reset = vec![QuotaWindowRecord {
        resets_at: None,
        ..at_boundary[0].clone()
    }];
    let no_reset_decision = evaluate_provider_decision(&cfg, &no_reset, None, None, now);
    assert!((no_reset_decision.soonest_reset_score - 25.0).abs() < 1e-6);

    let mut no_windows = cfg.clone();
    no_windows.quota.windows.clear();
    let empty_decision = evaluate_provider_decision(&no_windows, &[], None, None, now);
    assert!((empty_decision.soonest_reset_score - 100.0).abs() < 1e-6);

    // Unconfigured extra observed windows appear with exact staleness and 100 - used_pct headroom.
    let with_extra = vec![
        at_boundary[0].clone(),
        QuotaWindowRecord {
            provider: "kimi".to_string(),
            window_name: "daily".to_string(),
            used_pct: 40.0,
            resets_at: None,
            observed_at: now - stale_limit,
            source: "push".to_string(),
        },
        QuotaWindowRecord {
            provider: "kimi".to_string(),
            window_name: "monthly".to_string(),
            used_pct: 20.0,
            resets_at: None,
            observed_at: now - stale_limit - 1,
            source: "push".to_string(),
        },
    ];
    let budget = evaluate_provider_budget(&cfg, &with_extra, None, None, now);
    assert_eq!(budget.windows.len(), 3);
    assert_eq!(budget.windows[1].name, "daily");
    assert!(!budget.windows[1].stale);
    assert_eq!(budget.windows[1].headroom_pct, Some(60.0));
    assert_eq!(budget.windows[2].name, "monthly");
    assert!(budget.windows[2].stale);
}

#[test]
fn parse_quota_payload_enforces_window_count_source_length_and_used_pct_bounds() {
    let now = 1_800_000_000;
    let mk_win = |i: usize| QuotaPushWindow {
        name: format!("w{i}"),
        used_pct: 10.0,
        resets_at: None,
    };
    let empty = QuotaPushPayload {
        windows: Vec::new(),
        source: None,
    };
    assert!(parse_quota_payload("kimi", &empty, "push", now).is_err());

    let sixteen = QuotaPushPayload {
        windows: (0..16).map(mk_win).collect(),
        source: Some("a".repeat(64)),
    };
    assert_eq!(
        parse_quota_payload("kimi", &sixteen, "push", now)
            .expect("16 windows and 64-byte source ok")
            .len(),
        16
    );
    let seventeen = QuotaPushPayload {
        windows: (0..17).map(mk_win).collect(),
        source: None,
    };
    assert!(parse_quota_payload("kimi", &seventeen, "push", now).is_err());

    for bad_source in ["", "   ", &"a".repeat(65)] {
        let payload = QuotaPushPayload {
            windows: vec![mk_win(0)],
            source: Some(bad_source.to_string()),
        };
        assert!(parse_quota_payload("kimi", &payload, "push", now).is_err());
    }

    for ok_pct in [0.0, 100.0] {
        let payload = QuotaPushPayload {
            windows: vec![QuotaPushWindow {
                name: "weekly".to_string(),
                used_pct: ok_pct,
                resets_at: None,
            }],
            source: None,
        };
        assert!(parse_quota_payload("kimi", &payload, "push", now).is_ok());
    }
    for bad_pct in [-0.1, 100.1, f64::NAN, f64::INFINITY] {
        let payload = QuotaPushPayload {
            windows: vec![QuotaPushWindow {
                name: "weekly".to_string(),
                used_pct: bad_pct,
                resets_at: None,
            }],
            source: None,
        };
        assert!(parse_quota_payload("kimi", &payload, "push", now).is_err());
    }
}
