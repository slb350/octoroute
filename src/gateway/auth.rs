//! Inbound gateway authentication for static scoped client credentials.

use axum::http::{HeaderMap, header::AUTHORIZATION};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fmt};
use subtle::ConstantTimeEq;
use thiserror::Error;

const ANTHROPIC_API_KEY_HEADER: &str = "x-api-key";

/// Authorization tier attached to a configured static client key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientRole {
    /// Inference and model listing only.
    Inference,
    /// Inference plus lease management, budget/usage queries, and quota pushes.
    Orchestrator,
    /// Full control including runtime overrides, config reload, and metrics.
    Admin,
}

impl ClientRole {
    /// Whether this role satisfies an endpoint requiring `required`.
    pub const fn allows(self, required: Self) -> bool {
        matches!(
            (self, required),
            (Self::Admin, _)
                | (Self::Orchestrator, Self::Orchestrator | Self::Inference)
                | (Self::Inference, Self::Inference)
        )
    }
}

/// Resolved static client definition passed into [`ClientAuthenticator`].
pub struct ResolvedClientCredential {
    pub name: String,
    pub secret: SecretString,
    pub role: ClientRole,
    pub allowed_routes: Option<BTreeSet<String>>,
    pub force_local_only: bool,
    pub requests_per_minute: u32,
}

/// Non-secret client identity returned after successful authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedClient {
    pub name: String,
    pub role: ClientRole,
    pub allowed_routes: Option<BTreeSet<String>>,
    pub force_local_only: bool,
    pub requests_per_minute: u32,
}

impl AuthenticatedClient {
    /// Whether this client is permitted to dispatch the resolved virtual route.
    pub fn allows_route(&self, resolved_route: &str) -> bool {
        match &self.allowed_routes {
            Some(allowed) => allowed.contains(resolved_route),
            None => true,
        }
    }
}

struct StoredClient {
    digest: [u8; 32],
    identity: AuthenticatedClient,
}

/// Constant-time authenticator across all configured static client keys.
pub struct ClientAuthenticator {
    clients: Vec<StoredClient>,
}

impl ClientAuthenticator {
    /// Construct an authenticator from resolved static client credentials.
    pub fn new(credentials: Vec<ResolvedClientCredential>) -> Self {
        let clients = credentials
            .into_iter()
            .map(|cred| StoredClient {
                digest: Sha256::digest(cred.secret.expose_secret().as_bytes()).into(),
                identity: AuthenticatedClient {
                    name: cred.name,
                    role: cred.role,
                    allowed_routes: cred.allowed_routes,
                    force_local_only: cred.force_local_only,
                    requests_per_minute: cred.requests_per_minute,
                },
            })
            .collect();
        Self { clients }
    }

    /// Authenticate a request and borrow the matched identity without cloning.
    pub(crate) fn authorize_ref(
        &self,
        headers: &HeaderMap,
        accept_x_api_key: bool,
    ) -> Result<&AuthenticatedClient, AuthError> {
        let supplied = extract_credential(headers, accept_x_api_key)?;
        let digest: [u8; 32] = Sha256::digest(supplied.as_bytes()).into();

        // Compare against every configured client without early return so match
        // timing does not disclose which client index matched.
        let mut matched: Option<&AuthenticatedClient> = None;
        for client in &self.clients {
            if bool::from(client.digest.ct_eq(&digest)) {
                matched = Some(&client.identity);
            }
        }
        matched.ok_or(AuthError::Invalid)
    }

    /// Authenticate a request using `Authorization: Bearer` (and optionally `x-api-key`).
    pub fn authorize(
        &self,
        headers: &HeaderMap,
        accept_x_api_key: bool,
    ) -> Result<AuthenticatedClient, AuthError> {
        self.authorize_ref(headers, accept_x_api_key).cloned()
    }

    /// Authenticate and require at least `required_role`, borrowing the client identity.
    pub(crate) fn authorize_role_ref(
        &self,
        headers: &HeaderMap,
        accept_x_api_key: bool,
        required_role: ClientRole,
    ) -> Result<&AuthenticatedClient, AuthError> {
        let client = self.authorize_ref(headers, accept_x_api_key)?;
        if client.role.allows(required_role) {
            Ok(client)
        } else {
            Err(AuthError::Forbidden)
        }
    }

    /// Authenticate and require at least `required_role`.
    pub fn authorize_role(
        &self,
        headers: &HeaderMap,
        accept_x_api_key: bool,
        required_role: ClientRole,
    ) -> Result<AuthenticatedClient, AuthError> {
        self.authorize_role_ref(headers, accept_x_api_key, required_role)
            .cloned()
    }
}

impl fmt::Debug for ClientAuthenticator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClientAuthenticator")
            .field("client_count", &self.clients.len())
            .field("digests", &"[REDACTED]")
            .finish()
    }
}

/// Validates a single private bearer credential.
pub struct BearerAuthenticator {
    inner: ClientAuthenticator,
}

impl BearerAuthenticator {
    /// Construct an authenticator from a redacted configured secret.
    pub fn new(expected: SecretString) -> Self {
        Self {
            inner: ClientAuthenticator::new(vec![ResolvedClientCredential {
                name: "default".to_string(),
                secret: expected,
                role: ClientRole::Admin,
                allowed_routes: None,
                force_local_only: false,
                requests_per_minute: 120,
            }]),
        }
    }

    /// Validate exactly one RFC 6750-style bearer header.
    pub fn authorize(&self, headers: &HeaderMap) -> Result<(), AuthError> {
        self.inner.authorize_ref(headers, false).map(|_| ())
    }
}

impl fmt::Debug for BearerAuthenticator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BearerAuthenticator")
            .field("expected_digest", &"[REDACTED]")
            .finish()
    }
}

fn extract_credential(headers: &HeaderMap, accept_x_api_key: bool) -> Result<&str, AuthError> {
    let bearer = extract_bearer(headers)?;
    if !accept_x_api_key {
        return bearer.ok_or(AuthError::Missing);
    }
    let api_key = extract_x_api_key(headers)?;
    match (bearer, api_key) {
        (Some(bearer), Some(api_key)) => {
            let b_digest = Sha256::digest(bearer.as_bytes());
            let k_digest = Sha256::digest(api_key.as_bytes());
            if bool::from(b_digest.ct_eq(&k_digest)) {
                Ok(bearer)
            } else {
                Err(AuthError::Invalid)
            }
        }
        (Some(cred), None) | (None, Some(cred)) => Ok(cred),
        (None, None) => Err(AuthError::Missing),
    }
}

fn extract_bearer(headers: &HeaderMap) -> Result<Option<&str>, AuthError> {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(AuthError::Invalid);
    }
    let value = value.to_str().map_err(|_| AuthError::Invalid)?;
    let mut parts = value.split_ascii_whitespace();
    let scheme = parts.next().ok_or(AuthError::Invalid)?;
    let credential = parts.next().ok_or(AuthError::Invalid)?;
    if parts.next().is_some() || !scheme.eq_ignore_ascii_case("bearer") {
        return Err(AuthError::Invalid);
    }
    Ok(Some(credential))
}

fn extract_x_api_key(headers: &HeaderMap) -> Result<Option<&str>, AuthError> {
    let mut values = headers.get_all(ANTHROPIC_API_KEY_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(AuthError::Invalid);
    }
    let credential = value.to_str().map_err(|_| AuthError::Invalid)?.trim();
    if credential.is_empty() || credential.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(AuthError::Invalid);
    }
    Ok(Some(credential))
}

/// Authentication and authorization failures safe to return without credential details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AuthError {
    /// No authentication header was supplied.
    #[error("bearer authentication is required")]
    Missing,
    /// The header was malformed or did not match any configured credential.
    #[error("invalid bearer credential")]
    Invalid,
    /// The credential is valid but lacks the role required for this endpoint.
    #[error("credential role is not permitted for this operation")]
    Forbidden,
}

#[cfg(test)]
mod extract_tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn extract_x_api_key_rejects_empty_and_whitespace_keys() {
        for bad in ["   ", "worker secret"] {
            let mut headers = HeaderMap::new();
            headers.insert(ANTHROPIC_API_KEY_HEADER, HeaderValue::from_static(bad));
            assert_eq!(extract_x_api_key(&headers), Err(AuthError::Invalid));
        }
        let mut ok = HeaderMap::new();
        ok.insert(
            ANTHROPIC_API_KEY_HEADER,
            HeaderValue::from_static("valid-key"),
        );
        assert_eq!(extract_x_api_key(&ok), Ok(Some("valid-key")));
    }
}
