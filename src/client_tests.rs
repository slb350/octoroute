//! Unit tests for the thin HTTP CLI control-plane client.

use super::*;
use std::collections::BTreeMap;
use tempfile::TempDir;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

struct MapEnv(BTreeMap<&'static str, &'static str>);
impl Environment for MapEnv {
    fn get(&self, name: &str) -> Option<SecretString> {
        self.0
            .get(name)
            .map(|v| SecretString::from((*v).to_string()))
    }
}

#[test]
fn validate_segment_rejects_traversal_and_delimiters() {
    let over = "a".repeat(129);
    for bad in [
        "",
        ".",
        "..",
        "../admin",
        "a/b",
        "kimi?x=1",
        "kimi#frag",
        &over,
    ] {
        assert!(validate_segment("id", bad).is_err(), "must reject `{bad}`");
    }
    let exact = "a".repeat(128);
    for good in ["ls-123", "kimi_v1.2", "codex-native", &exact] {
        assert!(validate_segment("id", good).is_ok(), "must accept `{good}`");
    }
}

#[test]
fn build_endpoint_url_appends_segments_cleanly_under_subpath() {
    let base = Url::parse("http://127.0.0.1:8081/proxy/").expect("base");
    let segs = ["v1", "leases", "ls-1", "heartbeat"]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let url = build_endpoint_url(&base, &segs, &[("job_id", "slice-1".to_string())]).expect("url");
    assert_eq!(
        url.as_str(),
        "http://127.0.0.1:8081/proxy/v1/leases/ls-1/heartbeat?job_id=slice-1"
    );
}

#[test]
fn resolve_base_url_and_secret_handle_hosts_env_and_client_keys() {
    let dir = TempDir::new().expect("tempdir");
    let base_toml = include_str!("../config.toml");

    for (host, expected) in [
        ("0.0.0.0", "http://127.0.0.1:8081/"),
        ("192.168.1.50", "http://192.168.1.50:8081/"),
        ("::", "http://[::1]:8081/"),
        ("fd00::5", "http://[fd00::5]:8081/"),
    ] {
        let cfg_path = dir
            .path()
            .join(format!("cfg-{}.toml", host.replace(':', "_")));
        let content = base_toml.replacen("host = \"0.0.0.0\"", &format!("host = \"{host}\""), 1);
        std::fs::write(&cfg_path, content).expect("write cfg");
        let url = resolve_base_url_with_env(&cfg_path, None, Some("   ")).expect("url");
        assert_eq!(url.as_str(), expected, "host={host}");
    }

    let missing = dir.path().join("missing.toml");
    assert_eq!(
        resolve_base_url_with_env(&missing, Some("http://127.0.0.1:9999/sub"), None)
            .expect("override")
            .as_str(),
        "http://127.0.0.1:9999/sub/"
    );
    assert_eq!(
        resolve_base_url_with_env(&missing, None, Some("http://10.0.0.2:8081"))
            .expect("env")
            .as_str(),
        "http://10.0.0.2:8081/"
    );

    let custom_cfg = dir.path().join("custom.toml");
    std::fs::write(
        &custom_cfg,
        base_toml.replacen("OCTOROUTE_API_KEY", "CUSTOM_CLI_KEY", 1),
    )
    .expect("write custom cfg");
    std::fs::write(dir.path().join(".env"), "CUSTOM_CLI_KEY=dotenv-secret\n")
        .expect("write dotenv");
    assert_eq!(
        resolve_client_secret(&custom_cfg, Some("CUSTOM_CLI_KEY"))
            .expect("override secret")
            .expose_secret(),
        "dotenv-secret"
    );

    let blank_env = MapEnv(BTreeMap::from([
        ("OCTOROUTE_API_KEY", "   "),
        ("CUSTOM_CLI_KEY", "from-config"),
    ]));
    assert!(
        resolve_client_secret_with_env(&custom_cfg, Some("OCTOROUTE_API_KEY"), &blank_env).is_err()
    );
    assert_eq!(
        resolve_client_secret_with_env(&custom_cfg, None, &blank_env)
            .expect("fallback to config client key")
            .expose_secret(),
        "from-config"
    );
}

#[tokio::test]
async fn run_control_command_dispatches_budget_errors_and_release_usage_fields() {
    let dir = TempDir::new().expect("tempdir");
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, include_str!("../config.toml")).expect("cfg");
    std::fs::write(dir.path().join(".env"), "OCTOROUTE_API_KEY=cli-test-key\n").expect("env");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/budget"))
        .and(header("authorization", "Bearer cli-test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"config_version": 4})))
        .expect(1)
        .mount(&server)
        .await;
    run_control_command(&cfg_path, Some(&server.uri()), None, true, Command::Budget)
        .await
        .expect("budget succeeds");

    Mock::given(method("POST"))
        .and(path("/v1/admin/reload"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error": "denied"})))
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        run_control_command(&cfg_path, Some(&server.uri()), None, true, Command::Reload)
            .await
            .is_err()
    );

    // Release lease with zero tokens omits `usage`; each nonzero token field includes `usage`.
    Mock::given(method("DELETE"))
        .and(path("/v1/leases/ls-0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"released": true})))
        .mount(&server)
        .await;
    for (i, o, cr, cw, expect_usage) in [
        (0, 0, 0, 0, false),
        (1, 0, 0, 0, true),
        (0, 2, 0, 0, true),
        (0, 0, 3, 0, true),
        (0, 0, 0, 4, true),
    ] {
        let action = LeaseCommand::Release {
            lease_id: "ls-0".to_string(),
            outcome: Some("ok".to_string()),
            input_tokens: i,
            output_tokens: o,
            cache_read_tokens: cr,
            cache_write_tokens: cw,
        };
        run_control_command(
            &cfg_path,
            Some(&server.uri()),
            None,
            true,
            Command::Lease { action },
        )
        .await
        .expect("release succeeds");
        let reqs = server.received_requests().await.expect("requests");
        let body: Value = serde_json::from_slice(&reqs.last().expect("last").body).expect("json");
        assert_eq!(body.get("usage").is_some(), expect_usage);
    }

    // Cooldown clear dispatches DELETE /v1/providers/{name}/cooldown.
    Mock::given(method("DELETE"))
        .and(path("/v1/providers/kimi/cooldown"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"provider": "kimi", "cleared": true})),
        )
        .expect(1)
        .mount(&server)
        .await;
    run_control_command(
        &cfg_path,
        Some(&server.uri()),
        None,
        true,
        Command::Cooldown {
            action: CooldownCommand::Clear {
                provider: "kimi".to_string(),
            },
        },
    )
    .await
    .expect("cooldown clear succeeds");

    // Lease acquire sends normalized protocol and mode fields.
    Mock::given(method("POST"))
        .and(path("/v1/leases"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"lease_id": "ls-1"})))
        .expect(1)
        .mount(&server)
        .await;
    run_control_command(
        &cfg_path,
        Some(&server.uri()),
        None,
        true,
        Command::Lease {
            action: LeaseCommand::Acquire {
                route: "hybrid-factory".to_string(),
                privacy: None,
                protocol: Some("anthropic-messages".to_string()),
                mode: Some("proxy".to_string()),
                exclude_targets: Vec::new(),
                job: None,
                ttl: None,
                lease_id: None,
            },
        },
    )
    .await
    .expect("lease acquire succeeds");
    let reqs = server.received_requests().await.expect("requests");
    let lease_body: Value = serde_json::from_slice(&reqs.last().expect("last").body).expect("json");
    assert_eq!(lease_body["protocol"], "anthropic_messages");
    assert_eq!(lease_body["mode"], "proxy");

    // Usage query forwards route and until query parameters.
    Mock::given(method("GET"))
        .and(path("/v1/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totals": {"requests": 0}})))
        .expect(1)
        .mount(&server)
        .await;
    run_control_command(
        &cfg_path,
        Some(&server.uri()),
        None,
        true,
        Command::Usage {
            client: None,
            route: Some("strata-local".to_string()),
            job: None,
            lease: None,
            target: None,
            since: None,
            until: Some("2026-12-01T00:00:00Z".to_string()),
        },
    )
    .await
    .expect("usage succeeds");
    let reqs = server.received_requests().await.expect("requests");
    let last_url = &reqs.last().expect("last").url;
    assert_eq!(
        last_url.query(),
        Some("route=strata-local&until=2026-12-01T00%3A00%3A00Z")
    );
}
