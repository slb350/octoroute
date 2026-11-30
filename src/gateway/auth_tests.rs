use super::auth::{
    AuthError, BearerAuthenticator, ClientAuthenticator, ClientRole, ResolvedClientCredential,
};
use axum::http::{HeaderMap, HeaderValue, header::AUTHORIZATION};
use secrecy::SecretString;
use std::collections::BTreeSet;

fn authenticator() -> BearerAuthenticator {
    BearerAuthenticator::new(SecretString::from("correct-secret"))
}

fn scoped_authenticator() -> ClientAuthenticator {
    ClientAuthenticator::new(vec![
        ResolvedClientCredential {
            name: "worker".to_string(),
            secret: SecretString::from("worker-secret"),
            role: ClientRole::Inference,
            allowed_routes: Some(BTreeSet::from(["oxygen-worker".to_string()])),
            force_local_only: true,
            requests_per_minute: 30,
        },
        ResolvedClientCredential {
            name: "orchestrator".to_string(),
            secret: SecretString::from("orch-secret"),
            role: ClientRole::Orchestrator,
            allowed_routes: None,
            force_local_only: false,
            requests_per_minute: 120,
        },
        ResolvedClientCredential {
            name: "operator".to_string(),
            secret: SecretString::from("admin-secret"),
            role: ClientRole::Admin,
            allowed_routes: None,
            force_local_only: false,
            requests_per_minute: 240,
        },
    ])
}

#[test]
fn accepts_exact_bearer_credential() {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer correct-secret"),
    );

    assert_eq!(authenticator().authorize(&headers), Ok(()));
}

#[test]
fn bearer_scheme_is_case_insensitive() {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("bEaReR correct-secret"),
    );

    assert_eq!(authenticator().authorize(&headers), Ok(()));
}

#[test]
fn missing_credential_is_distinct_from_invalid_credential() {
    assert_eq!(
        authenticator().authorize(&HeaderMap::new()),
        Err(AuthError::Missing)
    );
}

#[test]
fn rejects_wrong_or_malformed_credentials_without_echoing_them() {
    for value in [
        "Bearer wrong-secret",
        "Basic correct-secret",
        "Bearer",
        "Bearer ",
        "Bearer correct-secret extra",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(value).expect("valid header fixture"),
        );

        let error = authenticator()
            .authorize(&headers)
            .expect_err("credential must be rejected");
        assert!(matches!(error, AuthError::Invalid));
        assert!(!error.to_string().contains(value));
        assert!(!format!("{error:?}").contains("correct-secret"));
    }
}

#[test]
fn authenticator_debug_output_redacts_the_secret() {
    let debug = format!("{:?}", authenticator());
    assert!(!debug.contains("correct-secret"));
    assert!(debug.contains("REDACTED"));

    let scoped_debug = format!("{:?}", scoped_authenticator());
    assert!(!scoped_debug.contains("worker-secret"));
    assert!(!scoped_debug.contains("admin-secret"));
    assert!(scoped_debug.contains("REDACTED"));
}

#[test]
fn scoped_clients_enforce_role_hierarchy_and_route_allowlist() {
    let auth = scoped_authenticator();

    let mut worker_headers = HeaderMap::new();
    worker_headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer worker-secret"),
    );
    let worker = auth
        .authorize_role(&worker_headers, false, ClientRole::Inference)
        .expect("worker allowed for inference");
    assert_eq!(worker.name, "worker");
    assert!(worker.force_local_only);
    assert!(worker.allows_route("oxygen-worker"));
    assert!(!worker.allows_route("cloud-sota"));
    assert_eq!(
        auth.authorize_role(&worker_headers, false, ClientRole::Orchestrator),
        Err(AuthError::Forbidden)
    );
    assert_eq!(
        auth.authorize_role(&worker_headers, false, ClientRole::Admin),
        Err(AuthError::Forbidden)
    );

    let mut orch_headers = HeaderMap::new();
    orch_headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer orch-secret"),
    );
    assert!(
        auth.authorize_role(&orch_headers, false, ClientRole::Orchestrator)
            .is_ok()
    );
    assert_eq!(
        auth.authorize_role(&orch_headers, false, ClientRole::Admin),
        Err(AuthError::Forbidden)
    );

    let mut admin_headers = HeaderMap::new();
    admin_headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer admin-secret"),
    );
    assert!(
        auth.authorize_role(&admin_headers, false, ClientRole::Admin)
            .is_ok()
    );
}

#[test]
fn messages_surface_accepts_x_api_key_and_rejects_mismatched_dual_headers() {
    let auth = scoped_authenticator();

    let mut key_only = HeaderMap::new();
    key_only.insert("x-api-key", HeaderValue::from_static("worker-secret"));
    assert_eq!(
        auth.authorize(&key_only, false),
        Err(AuthError::Missing),
        "x-api-key must be ignored on bearer-only endpoints"
    );
    let client = auth
        .authorize(&key_only, true)
        .expect("x-api-key accepted on /v1/messages");
    assert_eq!(client.name, "worker");

    let mut matching_dual = key_only.clone();
    matching_dual.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer worker-secret"),
    );
    assert_eq!(
        auth.authorize(&matching_dual, true)
            .expect("matching dual headers")
            .name,
        "worker"
    );

    let mut mismatched_dual = key_only;
    mismatched_dual.insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer admin-secret"),
    );
    assert_eq!(
        auth.authorize(&mismatched_dual, true),
        Err(AuthError::Invalid)
    );

    for bad_key in ["   ", "worker secret"] {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static(bad_key));
        assert_eq!(
            auth.authorize(&headers, true),
            Err(AuthError::Invalid),
            "malformed x-api-key `{bad_key}` must be rejected"
        );
    }
}
