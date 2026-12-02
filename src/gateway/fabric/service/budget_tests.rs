//! Mutation discriminators for budget snapshots, runtime overrides, staleness, and lease controls.

use super::{
    FabricGatewayService,
    budget::SetOverridePayload,
    control::{AcquireLeasePayload, HeartbeatLeasePayload, ReleaseLeasePayload},
};
use crate::gateway::{
    auth::{AuthenticatedClient, ClientRole},
    env::Environment,
    fabric::{
        FabricConfig, FabricTransport, RoutePrivacy,
        quota::{QuotaPushPayload, QuotaPushWindow},
        state::{LeaseMode, NewLeaseRequest},
        time_util::{format_rfc3339_utc, now_epoch_secs},
    },
};
use secrecy::SecretString;

struct TestEnv;
impl Environment for TestEnv {
    fn get(&self, name: &str) -> Option<SecretString> {
        (name == "OCTOROUTE_API_KEY").then(|| SecretString::from("test-secret".to_string()))
    }
}

fn make_service() -> FabricGatewayService<FabricTransport> {
    let mut cfg = FabricConfig::from_toml(include_str!("../../../../config.toml")).expect("config");
    cfg.server.state_db = ":memory:".to_string();
    FabricGatewayService::from_config(cfg, TestEnv).expect("service")
}

fn admin_client(force_local_only: bool) -> AuthenticatedClient {
    AuthenticatedClient {
        name: "admin".to_string(),
        role: ClientRole::Admin,
        allowed_routes: None,
        force_local_only,
        requests_per_minute: 120,
    }
}

#[tokio::test]
async fn budget_snapshot_overrides_staleness_and_control_validations_enforce_exact_bounds() {
    let svc = make_service();
    let now = now_epoch_secs();

    // Kimi has a configured weekly window with no observation yet -> stale.
    assert!(svc.any_quota_stale(&svc.runtime()));
    svc.push_provider_quota(
        "kimi",
        QuotaPushPayload {
            windows: vec![
                QuotaPushWindow {
                    name: "weekly".to_string(),
                    used_pct: 40.0,
                    resets_at: Some(format_rfc3339_utc(now + 3_600)),
                },
                QuotaPushWindow {
                    name: "past".to_string(),
                    used_pct: 10.0,
                    resets_at: Some(format_rfc3339_utc(now - 60)),
                },
                QuotaPushWindow {
                    name: "now_win".to_string(),
                    used_pct: 10.0,
                    resets_at: Some(format_rfc3339_utc(now)),
                },
            ],
            source: Some("push".to_string()),
        },
    )
    .expect("push quota");
    assert!(!svc.any_quota_stale(&svc.runtime()));

    // Override validation bounds: NaN/out-of-range caps, hard < admit vs hard == admit,
    // TTL 0 / MAX / MAX+1, until_reset future selection, reason 256 / 257 / control.
    let mk_ov = || SetOverridePayload {
        drained: false,
        admit_cap_pct: None,
        hard_cap_pct: None,
        ttl_s: Some(60),
        until_reset: false,
        reason: None,
    };
    for bad in [f64::NAN, -1.0, 101.0] {
        assert!(
            svc.set_provider_override(
                "kimi",
                SetOverridePayload {
                    admit_cap_pct: Some(bad),
                    ..mk_ov()
                }
            )
            .is_err()
        );
        assert!(
            svc.set_provider_override(
                "kimi",
                SetOverridePayload {
                    hard_cap_pct: Some(bad),
                    ..mk_ov()
                }
            )
            .is_err()
        );
    }
    assert!(
        svc.set_provider_override(
            "kimi",
            SetOverridePayload {
                admit_cap_pct: Some(80.0),
                hard_cap_pct: Some(79.0),
                ..mk_ov()
            }
        )
        .is_err()
    );
    svc.set_provider_override(
        "kimi",
        SetOverridePayload {
            admit_cap_pct: Some(80.0),
            hard_cap_pct: Some(80.0),
            ttl_s: Some(604_800),
            reason: Some("a".repeat(256)),
            ..mk_ov()
        },
    )
    .expect("equal caps, 7-day max ttl (604800s), 256-byte reason ok");
    assert!(
        svc.set_provider_override(
            "kimi",
            SetOverridePayload {
                ttl_s: Some(0),
                ..mk_ov()
            }
        )
        .is_err()
    );
    assert!(
        svc.set_provider_override(
            "kimi",
            SetOverridePayload {
                ttl_s: Some(604_801),
                ..mk_ov()
            }
        )
        .is_err()
    );
    for bad_reason in ["a".repeat(257), "bad\nline".to_string()] {
        assert!(
            svc.set_provider_override(
                "kimi",
                SetOverridePayload {
                    reason: Some(bad_reason),
                    ..mk_ov()
                }
            )
            .is_err()
        );
    }
    let until_reset = svc
        .set_provider_override(
            "kimi",
            SetOverridePayload {
                ttl_s: None,
                until_reset: true,
                ..mk_ov()
            },
        )
        .expect("until_reset picks future window");
    assert_eq!(until_reset.expires_at, format_rfc3339_utc(now + 3_600));
    assert!(
        svc.set_provider_override(
            "zai",
            SetOverridePayload {
                ttl_s: None,
                until_reset: true,
                ..mk_ov()
            }
        )
        .is_err()
    );

    assert!(svc.clear_provider_override("missing").is_err());
    assert!(svc.clear_provider_override("kimi").expect("clear existing"));
    assert!(!svc.clear_provider_override("kimi").expect("clear absent"));

    // Budget snapshot lane capacity & pinned-turn flags (enabled vs disabled vs hard-capped).
    for idx in 0..2 {
        svc.store
            .try_acquire_lease(&NewLeaseRequest {
                lease_id: format!("zai-{idx}"),
                client_name: "admin".to_string(),
                route: "cloud-sota".to_string(),
                mode: LeaseMode::Proxy,
                target_kind: "provider".to_string(),
                target_name: "zai".to_string(),
                member_name: None,
                resource_group: None,
                model: "glm-5.3".to_string(),
                model_revision: None,
                protocol: Some("open_ai".to_string()),
                privacy: "cloud_only".to_string(),
                job_id: None,
                now_secs: now,
                ttl_secs: 600,
                target_max_sessions: 2,
                member_max_sessions: None,
                group_max_sessions: None,
            })
            .expect("acquire zai lane");
    }
    svc.push_provider_quota(
        "kimi",
        QuotaPushPayload {
            windows: vec![QuotaPushWindow {
                name: "weekly".to_string(),
                used_pct: 99.0,
                resets_at: Some(format_rfc3339_utc(now + 72 * 3_600)),
            }],
            source: None,
        },
    )
    .expect("hard-cap kimi");
    let snap = svc.budget_snapshot();
    let zai_b = snap
        .providers
        .iter()
        .find(|p| p.name == "zai")
        .expect("zai");
    assert!(!zai_b.available_for_new_lease);
    assert!(zai_b.available_for_pinned_turn);
    let openrouter_b = snap
        .providers
        .iter()
        .find(|p| p.name == "openrouter")
        .expect("or");
    assert!(openrouter_b.available_for_new_lease);
    let openai_b = snap
        .providers
        .iter()
        .find(|p| p.name == "openai")
        .expect("openai");
    assert!(!openai_b.available_for_pinned_turn);
    let kimi_b = snap
        .providers
        .iter()
        .find(|p| p.name == "kimi")
        .expect("kimi");
    assert!(!kimi_b.available_for_pinned_turn);

    // Lease control boundaries: force_local_only vs payload privacy, custom lease_id, ttl, list, heartbeat, outcome.
    let mk_acq = || AcquireLeasePayload {
        route: "cloud-sota".to_string(),
        privacy: None,
        protocol: None,
        mode: None,
        exclude_targets: Vec::new(),
        job_id: None,
        ttl_s: Some(10),
        lease_id: None,
    };
    assert!(
        svc.acquire_lease(&admin_client(true), mk_acq())
            .await
            .is_err()
    );
    assert!(
        svc.acquire_lease(
            &admin_client(false),
            AcquireLeasePayload {
                privacy: Some(RoutePrivacy::LocalOnly),
                ..mk_acq()
            }
        )
        .await
        .is_err()
    );
    assert!(
        svc.acquire_lease(
            &admin_client(false),
            AcquireLeasePayload {
                lease_id: Some("../bad".to_string()),
                ..mk_acq()
            }
        )
        .await
        .is_err()
    );
    assert!(
        svc.acquire_lease(
            &admin_client(false),
            AcquireLeasePayload {
                ttl_s: Some(9),
                ..mk_acq()
            }
        )
        .await
        .is_err()
    );
    let acquired = svc
        .acquire_lease(
            &admin_client(false),
            AcquireLeasePayload {
                lease_id: Some("custom-ls-1".to_string()),
                ttl_s: Some(10),
                ..mk_acq()
            },
        )
        .await
        .expect("acquire custom lease");
    assert_eq!(acquired.lease_id, "custom-ls-1");
    assert!(
        svc.list_leases()
            .expect("list")
            .iter()
            .any(|l| l.lease_id == "custom-ls-1")
    );
    assert!(
        svc.heartbeat_lease("custom-ls-1", HeartbeatLeasePayload { ttl_s: Some(9) })
            .is_err()
    );
    svc.heartbeat_lease("custom-ls-1", HeartbeatLeasePayload { ttl_s: Some(10) })
        .expect("min ttl heartbeat ok");
    for bad_outcome in ["   ".to_string(), "a".repeat(129), "bad\nline".to_string()] {
        assert!(
            svc.release_lease(
                "custom-ls-1",
                ReleaseLeasePayload {
                    outcome: Some(bad_outcome),
                    usage: None
                }
            )
            .is_err()
        );
    }
    let released = svc
        .release_lease(
            "custom-ls-1",
            ReleaseLeasePayload {
                outcome: Some("a".repeat(128)),
                usage: None,
            },
        )
        .expect("128-byte outcome ok");
    assert_eq!(released.outcome.as_deref().map(str::len), Some(128));
}
