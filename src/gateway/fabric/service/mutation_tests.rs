//! Mutation discriminators for service-level boundaries and route decisions.

use super::runtime::READINESS_SNAPSHOT_TTL;
use super::*;
use crate::gateway::fabric::{
    FabricTransport, PoolLease, PreparedUpstreamResponse, ProviderAdmissionState, ProviderLease,
};
use axum::http::{HeaderValue, header::AUTHORIZATION};
use secrecy::SecretString;
use serde_json::json;
use std::{collections::BTreeMap, time::Duration};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

#[derive(Debug, Clone, Copy)]
struct InboundEnvironment;

impl Environment for InboundEnvironment {
    fn get(&self, name: &str) -> Option<SecretString> {
        (name == "OCTOROUTE_API_KEY").then(|| SecretString::from("inbound-test-key".to_string()))
    }
}

fn snapshot(
    pools: impl IntoIterator<Item = (&'static str, PoolAdmissionState)>,
    providers: impl IntoIterator<Item = (&'static str, ProviderAdmissionState)>,
) -> FabricReadiness {
    FabricReadiness {
        pools: pools
            .into_iter()
            .map(|(name, state)| (name.to_string(), state))
            .collect(),
        providers: providers
            .into_iter()
            .map(|(name, state)| (name.to_string(), state))
            .collect(),
        quota_stale: false,
    }
}

#[test]
fn readiness_accessors_and_aggregate_states_preserve_each_target_class() {
    let pool_ready = snapshot(
        [("workers", PoolAdmissionState::Ready)],
        [("cloud", ProviderAdmissionState::Unavailable)],
    );
    assert_eq!(
        pool_ready.pools(),
        &BTreeMap::from([("workers".to_string(), PoolAdmissionState::Ready)])
    );
    assert!(pool_ready.is_ready());
    assert!(pool_ready.is_degraded());

    let provider_ready = snapshot(
        [("workers", PoolAdmissionState::Busy)],
        [("cloud", ProviderAdmissionState::Ready)],
    );
    assert!(provider_ready.is_ready());
    assert!(!provider_ready.is_degraded());

    let unavailable = snapshot(
        [("workers", PoolAdmissionState::Unhealthy)],
        [("cloud", ProviderAdmissionState::Unavailable)],
    );
    assert!(!unavailable.is_ready());
    assert!(!unavailable.is_degraded());
}

#[test]
fn readiness_snapshot_expires_exactly_at_its_ttl() {
    let probed_at = Instant::now();
    let readiness = snapshot([("workers", PoolAdmissionState::Ready)], std::iter::empty());
    let cached = (probed_at, readiness);

    assert!(fresh_readiness_snapshot(Some(&cached), probed_at).is_some());
    assert!(
        fresh_readiness_snapshot(
            Some(&cached),
            probed_at + READINESS_SNAPSHOT_TTL - Duration::from_nanos(1),
        )
        .is_some()
    );
    assert!(fresh_readiness_snapshot(Some(&cached), probed_at + READINESS_SNAPSHOT_TTL).is_none());
    assert!(
        fresh_readiness_snapshot(
            Some(&cached),
            probed_at + READINESS_SNAPSHOT_TTL + Duration::from_nanos(1),
        )
        .is_none()
    );
    assert!(fresh_readiness_snapshot(None, probed_at).is_none());
}

fn authenticated_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer inbound-test-key"),
    );
    headers
}

fn config() -> FabricConfig {
    let mut cfg = FabricConfig::from_toml(include_str!("../../../../config.toml"))
        .expect("repository config");
    cfg.server.state_db = ":memory:".to_string();
    cfg
}

fn service(config: FabricConfig) -> FabricGatewayService<FabricTransport> {
    FabricGatewayService::from_config(config, InboundEnvironment).expect("service")
}

#[tokio::test]
async fn direct_chat_body_size_boundary_is_exact() {
    let body = Bytes::from_static(b"{}");

    let mut exact_config = config();
    exact_config.server.max_request_bytes = body.len();
    let exact = service(exact_config)
        .handle_chat(&authenticated_headers(), body.clone())
        .await;
    assert_eq!(exact.status(), StatusCode::BAD_REQUEST);

    let mut over_config = config();
    over_config.server.max_request_bytes = body.len() - 1;
    let over = service(over_config)
        .handle_chat(&authenticated_headers(), body)
        .await;
    assert_eq!(over.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[test]
fn metadata_header_size_boundary_is_exact() {
    let exact_headers = authenticated_headers();
    let exact_bytes = header_bytes(&exact_headers);
    let mut exact_config = config();
    exact_config.server.max_header_bytes = exact_bytes;
    assert!(
        service(exact_config)
            .authorize_role(&exact_headers, ClientRole::Admin)
            .is_ok()
    );

    let mut over_headers = exact_headers;
    over_headers.insert("x-extra", HeaderValue::from_static("x"));
    let mut over_config = config();
    over_config.server.max_header_bytes = exact_bytes;
    assert!(matches!(
        service(over_config).authorize_role(&over_headers, ClientRole::Admin),
        Err(MetadataAuthorizationError::HeadersTooLarge)
    ));
}

#[derive(Debug, Clone, Copy)]
struct FailingTransport;

impl FabricUpstreamTransport for FailingTransport {
    type Error = FabricTransportError;

    async fn local(&self, _lease: PoolLease) -> Result<PreparedUpstreamResponse, Self::Error> {
        Err(FabricTransportError::InvalidProviderResponse)
    }

    async fn provider(
        &self,
        _lease: ProviderLease,
    ) -> Result<PreparedUpstreamResponse, Self::Error> {
        Err(FabricTransportError::InvalidProviderResponse)
    }
}

async fn mount_local_admission(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/slots"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"is_processing": false}])))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions/input_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 32})))
        .mount(server)
        .await;
}

#[tokio::test]
async fn terminal_local_transport_failure_never_falls_forward() {
    let server = MockServer::start().await;
    mount_local_admission(&server).await;
    let mut config = config();
    let workers = config.local_pools.get_mut("workers").expect("workers");
    workers.members.truncate(1);
    workers.members[0].base_url = reqwest::Url::parse(&server.uri()).expect("mock URL");
    let service =
        FabricGatewayService::new(config, InboundEnvironment, FailingTransport).expect("service");
    let body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "worker",
            "messages": [{"role": "user", "content": "stay on this step"}]
        }))
        .expect("request JSON"),
    );

    let response = service.handle_chat(&authenticated_headers(), body).await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(service.metrics_text().contains(
        "octoroute_fabric_pool_fallbacks_total{pool=\"workers\",trigger=\"precommit_failure\"} 0"
    ));

    // Implicit Turn-1 session failure before commitment rolls back the acquired lease.
    let mut sess_headers = authenticated_headers();
    sess_headers.insert(
        "x-octoroute-session",
        HeaderValue::from_static("implicit-rb"),
    );
    let body = Bytes::from(
        serde_json::to_vec(&json!({
            "model": "worker",
            "messages": [{"role": "user", "content": "rollback me"}]
        }))
        .expect("json"),
    );
    let resp = service.handle_chat(&sess_headers, body).await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let rolled_back = service
        .store
        .get_lease("implicit-rb")
        .expect("lookup")
        .expect("lease row exists");
    assert!(rolled_back.released_at.is_some());
}

#[tokio::test]
async fn service_guards_reset_headers_body_chunks_and_tier_helper_are_exact() {
    use super::responses::attach_reset_headers;
    use super::routing::tier_needs_dynamic_order;
    use super::runtime::{BodyReadError, read_bounded_body};
    use crate::gateway::fabric::{RouteTarget, RouteTier, TierStrategy};
    use axum::body::Body;

    // restart_required_fields_changed detects host, port, and state_db independently.
    let base = config();
    assert!(!restart_required_fields_changed(&base.server, &base.server));
    let mut host_changed = base.server.clone();
    host_changed.host = "127.0.0.1".parse().expect("ip");
    assert!(restart_required_fields_changed(&base.server, &host_changed));
    let mut port_changed = base.server.clone();
    port_changed.port += 1;
    assert!(restart_required_fields_changed(&base.server, &port_changed));
    let mut db_changed = base.server.clone();
    db_changed.state_db = "other.sqlite".to_string();
    assert!(restart_required_fields_changed(&base.server, &db_changed));

    // x-api-key accepted on AnthropicMessages, rejected on ChatCompletions.
    let svc = service(config());
    let mut x_key = HeaderMap::new();
    x_key.insert("x-api-key", HeaderValue::from_static("inbound-test-key"));
    assert_eq!(
        svc.handle_inference_bytes(
            &x_key,
            Bytes::from_static(b"{}"),
            InboundProtocol::AnthropicMessages
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        svc.handle_inference_bytes(
            &x_key,
            Bytes::from_static(b"{}"),
            InboundProtocol::ChatCompletions
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    // Exact header byte bounds on both check_role and preflight (handle_chat).
    let exact_headers = authenticated_headers();
    let exact_bytes = header_bytes(&exact_headers);
    let mut exact_cfg = config();
    exact_cfg.server.max_header_bytes = exact_bytes;
    let exact_svc = service(exact_cfg);
    assert!(
        exact_svc
            .check_role(&exact_headers, ClientRole::Admin)
            .is_ok()
    );
    assert_eq!(
        exact_svc
            .handle_chat(&exact_headers, Bytes::from_static(b"{}"))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut over_headers = exact_headers;
    over_headers.insert("x-e", HeaderValue::from_static("1"));
    assert!(matches!(
        exact_svc.check_role(&over_headers, ClientRole::Admin),
        Err(MetadataAuthorizationError::HeadersTooLarge)
    ));
    assert_eq!(
        exact_svc
            .handle_chat(&over_headers, Bytes::from_static(b"{}"))
            .await
            .status(),
        StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE
    );

    // read_bounded_body exact 2-chunk and 3-chunk bounds.
    let mk_body = |parts: Vec<&'static [u8]>| {
        Body::from_stream(futures_util::stream::iter(
            parts
                .into_iter()
                .map(|p| Ok::<Bytes, std::io::Error>(Bytes::from_static(p))),
        ))
    };
    assert_eq!(
        read_bounded_body(mk_body(vec![b"ab", b"cd"]), 4).await.ok(),
        Some(Bytes::from_static(b"abcd"))
    );
    assert!(matches!(
        read_bounded_body(mk_body(vec![b"ab", b"cde"]), 4).await,
        Err(BodyReadError::TooLarge)
    ));
    assert_eq!(
        read_bounded_body(mk_body(vec![b"ab", b"cd", b"ef"]), 6)
            .await
            .ok(),
        Some(Bytes::from_static(b"abcdef"))
    );
    assert!(matches!(
        read_bounded_body(mk_body(vec![b"ab", b"cd", b"efg"]), 6).await,
        Err(BodyReadError::TooLarge)
    ));

    // attach_reset_headers computes exact `ts - now_secs`.
    let resp = attach_reset_headers(
        Response::new(Body::empty()),
        Some(1_800_000_045),
        1_800_000_000,
    );
    assert_eq!(resp.headers()["retry-after"], "45");

    // tier_needs_dynamic_order discriminates strategy and length.
    let two_targets = vec![
        RouteTarget::Provider("kimi".into()),
        RouteTarget::Provider("zai".into()),
    ];
    assert!(!tier_needs_dynamic_order(&RouteTier {
        strategy: TierStrategy::Ordered,
        targets: two_targets.clone()
    }));
    assert!(!tier_needs_dynamic_order(&RouteTier {
        strategy: TierStrategy::MostHeadroom,
        targets: vec![RouteTarget::Provider("kimi".into())]
    }));
    assert!(tier_needs_dynamic_order(&RouteTier {
        strategy: TierStrategy::MostHeadroom,
        targets: two_targets
    }));
}

#[cfg(unix)]
#[tokio::test]
async fn background_maintenance_polls_only_enabled_provider_quota_commands() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let kimi_script = crate::gateway::fabric::test_support::write_executable_fixture(
        dir.path(),
        "poll-kimi.sh",
        "#!/bin/sh\nprintf '%s' '{\"windows\":[{\"name\":\"weekly\",\"used_pct\":22.0}]}'\n",
    );
    let openai_script = crate::gateway::fabric::test_support::write_executable_fixture(
        dir.path(),
        "poll-openai.sh",
        "#!/bin/sh\nprintf '%s' '{\"windows\":[{\"name\":\"weekly\",\"used_pct\":99.0}]}'\n",
    );
    let mut cfg = config();
    cfg.providers.get_mut("kimi").expect("kimi").quota.command =
        Some(vec![kimi_script.display().to_string()]);
    let openai = cfg.providers.get_mut("openai").expect("openai");
    openai.enabled = false;
    openai.quota.command = Some(vec![openai_script.display().to_string()]);

    let svc = service(cfg);
    for _ in 0..150 {
        if !svc
            .store
            .provider_quota_windows("kimi")
            .expect("rows")
            .is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        svc.store
            .provider_quota_windows("kimi")
            .expect("kimi")
            .len(),
        1
    );
    assert!(
        svc.store
            .provider_quota_windows("openai")
            .expect("openai")
            .is_empty()
    );
}
