//! Authenticated v4 orchestration with atomic config reload, scoped auth, and SQLite state.

mod budget;
pub(crate) mod control;
mod local_step;
mod provider_step;
mod responses;
mod routing;
mod runtime;

#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod mutation_tests;
#[cfg(test)]
mod routing_tests;

pub use runtime::{FabricGatewayServiceBuildError, FabricReadiness, ReloadError};

use responses::route_error;
use routing::DispatchContext;
use runtime::{
    LiveRuntime, ReloadSource, body_read_error_response, build_live_runtime,
    fresh_readiness_snapshot, read_bounded_body_before_deadline,
};

use super::http_support::{
    MetadataAuthorizationError, error_response, header_bytes, hold_response_guard,
    metadata_authorization_error, rate_limit_response,
};
use super::{
    FabricConfig, FabricTransport, FabricTransportError, FabricUpstreamTransport,
    PoolAdmissionState, PrivacyDirective, net_guard::build_local_http_client,
    policy::RequestDirectives, state::StateStore,
};
use crate::gateway::{
    auth::{AuthError, AuthenticatedClient, ClientRole},
    env::{DotenvEnvironment, Environment, ProcessEnvironment},
    http_client::build as build_http_client,
    request::{GatewayRequest, InboundProtocol},
};
use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, Request, Response, StatusCode},
};
use futures_util::future::join_all;
use reqwest::Client;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, OwnedSemaphorePermit};
use uuid::Uuid;

const DESTINATION_HEADER: &str = "x-octoroute-destination";
const REASON_HEADER: &str = "x-octoroute-reason";
const UPSTREAM_HEADER: &str = "x-octoroute-upstream";
const ROUTE_HEADER: &str = "x-octoroute-route";
const POOL_HEADER: &str = "x-octoroute-pool";
const MEMBER_HEADER: &str = "x-octoroute-member";
const MODEL_REVISION_HEADER: &str = "x-octoroute-model-revision";
const PROVIDER_HEADER: &str = "x-octoroute-provider";
const SESSION_HEADER: &str = "x-octoroute-session";
const RESET_AT_HEADER: &str = "x-octoroute-reset-at";
pub(super) const TARGET_HEADER: &str = "x-octoroute-target";

/// Executable v4 gateway service with hot reload and embedded SQLite state.
pub struct FabricGatewayService<T> {
    live: RwLock<Arc<LiveRuntime>>,
    pub(super) store: StateStore,
    pub(super) transport: T,
    provider_client: Client,
    reload_source: Option<ReloadSource>,
    readiness_cache: Mutex<Option<(Instant, FabricReadiness)>>,
}

impl<T> FabricGatewayService<T>
where
    T: FabricUpstreamTransport,
{
    /// Build the v4 service without resolving provider credentials.
    pub fn new<E>(
        config: FabricConfig,
        environment: E,
        transport: T,
    ) -> Result<Self, FabricGatewayServiceBuildError>
    where
        E: Environment + Send + Sync + 'static,
    {
        let provider_client = build_http_client().map_err(FabricTransportError::HttpClient)?;
        let local_client = build_local_http_client(
            config.local_ip_policy(),
            config.server.local_ca_cert_path.as_deref().map(Path::new),
        )?;
        let store = StateStore::open_configured(&config.server.state_db)?;
        Self::with_clients_and_store(
            config,
            environment,
            transport,
            local_client,
            provider_client,
            store,
            None,
        )
    }

    /// Build the v4 service over caller-supplied pooled HTTP clients and an explicit SQLite store.
    #[cfg(test)]
    pub(crate) fn with_client<E>(
        config: FabricConfig,
        environment: E,
        transport: T,
        client: Client,
    ) -> Result<Self, FabricGatewayServiceBuildError>
    where
        E: Environment + Send + Sync + 'static,
    {
        let store = StateStore::in_memory()?;
        Self::with_clients_and_store(
            config,
            environment,
            transport,
            client.clone(),
            client,
            store,
            None,
        )
    }

    fn with_clients_and_store<E>(
        config: FabricConfig,
        environment: E,
        transport: T,
        local_client: Client,
        provider_client: Client,
        store: StateStore,
        reload_source: Option<ReloadSource>,
    ) -> Result<Self, FabricGatewayServiceBuildError>
    where
        E: Environment + Send + Sync + 'static,
    {
        let runtime = build_live_runtime(
            config,
            Arc::new(environment),
            local_client,
            provider_client.clone(),
            &store,
        )?;
        Ok(Self {
            live: RwLock::new(Arc::new(runtime)),
            store,
            transport,
            provider_client,
            reload_source,
            readiness_cache: Mutex::new(None),
        })
    }

    fn runtime(&self) -> Arc<LiveRuntime> {
        Arc::clone(
            &self
                .live
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Atomically swap in a freshly validated configuration + `.env` while keeping active streams/leases intact.
    pub fn reload_from_config<E>(
        &self,
        config: FabricConfig,
        environment: E,
    ) -> Result<(), FabricGatewayServiceBuildError>
    where
        E: Environment + Send + Sync + 'static,
    {
        let local_client = build_local_http_client(
            config.local_ip_policy(),
            config.server.local_ca_cert_path.as_deref().map(Path::new),
        )?;
        let next = build_live_runtime(
            config,
            Arc::new(environment),
            local_client,
            self.provider_client.clone(),
            &self.store,
        )?;
        {
            let mut guard = self
                .live
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if restart_required_fields_changed(&guard.config.server, &next.config.server) {
                tracing::warn!(
                    "server.host, server.port, and server.state_db changes require a process restart to take effect"
                );
            }
            *guard = Arc::new(next);
        }
        if let Ok(mut cache) = self.readiness_cache.try_lock() {
            *cache = None;
        }
        tracing::info!("Octoroute configuration reloaded atomically");
        Ok(())
    }

    /// Reload configuration and optional `.env` from the configured filesystem path.
    pub fn reload_from_disk(&self) -> Result<(), ReloadError> {
        let Some(source) = &self.reload_source else {
            return Err(ReloadError::NoConfigPath);
        };
        let input = std::fs::read_to_string(&source.config_path).map_err(ReloadError::ReadFile)?;
        let config = FabricConfig::from_toml(&input)?;
        let environment =
            DotenvEnvironment::from_optional_path(&source.dotenv_path, ProcessEnvironment)
                .map_err(|e| ReloadError::Dotenv(e.to_string()))?;
        self.reload_from_config(config, environment)?;
        Ok(())
    }

    /// Handle one OpenAI Chat Completions request from pre-read bytes (useful in unit tests).
    pub async fn handle_chat(&self, headers: &HeaderMap, bytes: Bytes) -> Response<Body> {
        self.handle_inference_bytes(headers, bytes, InboundProtocol::ChatCompletions)
            .await
    }

    /// Handle one bounded HTTP OpenAI Chat Completions request.
    pub async fn handle_http_chat(&self, request: Request<Body>) -> Response<Body> {
        self.handle_http_inference(request, InboundProtocol::ChatCompletions)
            .await
    }

    /// Handle one bounded HTTP inference request for `protocol`.
    pub async fn handle_http_inference(
        &self,
        request: Request<Body>,
        protocol: InboundProtocol,
    ) -> Response<Body> {
        let runtime = self.runtime();
        let (parts, body) = request.into_parts();
        let accept_x_api_key = protocol == InboundProtocol::AnthropicMessages;
        let (request_id, client, permit) =
            match self.preflight(&runtime, &parts.headers, accept_x_api_key) {
                Ok(preflight) => preflight,
                Err(response) => return *response,
            };
        let bytes = match read_bounded_body_before_deadline(
            body,
            runtime.config.server.max_request_bytes,
            Duration::from_millis(runtime.config.server.request_body_timeout_ms),
        )
        .await
        {
            Ok(bytes) => bytes,
            Err(error) => {
                return hold_response_guard(body_read_error_response(error, &request_id), permit);
            }
        };
        let response = self
            .handle_authorized_inference(
                &runtime,
                client,
                &parts.headers,
                bytes,
                protocol,
                &request_id,
            )
            .await;
        hold_response_guard(response, permit)
    }

    /// Handle one bounded inference request from pre-read bytes for `protocol`.
    pub async fn handle_inference_bytes(
        &self,
        headers: &HeaderMap,
        bytes: Bytes,
        protocol: InboundProtocol,
    ) -> Response<Body> {
        let runtime = self.runtime();
        let accept_x_api_key = protocol == InboundProtocol::AnthropicMessages;
        let (request_id, client, permit) = match self.preflight(&runtime, headers, accept_x_api_key)
        {
            Ok(preflight) => preflight,
            Err(response) => return *response,
        };
        if bytes.len() > runtime.config.server.max_request_bytes {
            return hold_response_guard(
                error_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request body exceeds the configured size limit",
                    "invalid_request_error",
                    "request_too_large",
                    &request_id,
                ),
                permit,
            );
        }
        let response = self
            .handle_authorized_inference(&runtime, client, headers, bytes, protocol, &request_id)
            .await;
        hold_response_guard(response, permit)
    }

    pub(super) fn authorize_role(
        &self,
        headers: &HeaderMap,
        required_role: ClientRole,
    ) -> Result<AuthenticatedClient, MetadataAuthorizationError> {
        let runtime = self.runtime();
        if header_bytes(headers) > runtime.config.server.max_header_bytes {
            return Err(MetadataAuthorizationError::HeadersTooLarge);
        }
        runtime
            .authenticator
            .authorize_role(headers, false, required_role)
            .map_err(|error| match error {
                AuthError::Forbidden => MetadataAuthorizationError::Forbidden,
                AuthError::Missing | AuthError::Invalid => MetadataAuthorizationError::Unauthorized,
            })
    }

    /// Zero-clone role gate for control/admin/readiness endpoints that do not need client metadata.
    pub(super) fn check_role(
        &self,
        headers: &HeaderMap,
        required_role: ClientRole,
    ) -> Result<(), MetadataAuthorizationError> {
        let runtime = self.runtime();
        if header_bytes(headers) > runtime.config.server.max_header_bytes {
            return Err(MetadataAuthorizationError::HeadersTooLarge);
        }
        runtime
            .authenticator
            .authorize_role_ref(headers, false, required_role)
            .map(|_| ())
            .map_err(|error| match error {
                AuthError::Forbidden => MetadataAuthorizationError::Forbidden,
                AuthError::Missing | AuthError::Invalid => MetadataAuthorizationError::Unauthorized,
            })
    }

    pub fn model_ids(&self) -> Vec<String> {
        self.runtime().model_ids.clone()
    }

    pub async fn cached_readiness(&self) -> FabricReadiness {
        let mut cached = self.readiness_cache.lock().await;
        if let Some(readiness) = fresh_readiness_snapshot(cached.as_ref(), Instant::now()) {
            return readiness;
        }
        let readiness = self.readiness().await;
        *cached = Some((Instant::now(), readiness.clone()));
        readiness
    }

    pub async fn readiness(&self) -> FabricReadiness {
        let runtime = self.runtime();
        let probes = runtime
            .reachable_pools
            .iter()
            .filter_map(|name| {
                runtime
                    .config
                    .local_pools
                    .get(name)
                    .map(|pool_config| (name, pool_config))
            })
            .map(|(name, pool_config)| {
                let pool = runtime.pools.get(name).cloned();
                let name = name.clone();
                let enabled = pool_config.enabled;
                async move {
                    let state = if !enabled {
                        PoolAdmissionState::Disabled
                    } else {
                        match pool {
                            Some(pool) => pool.readiness_state().await,
                            None => PoolAdmissionState::Unhealthy,
                        }
                    };
                    (name, state)
                }
            });
        FabricReadiness {
            pools: join_all(probes).await.into_iter().collect(),
            providers: runtime
                .providers
                .readiness(&runtime.reachable_providers)
                .await,
            quota_stale: self.any_quota_stale(&runtime),
        }
    }

    pub fn metrics_text(&self) -> String {
        let runtime = self.runtime();
        runtime.metrics.render(&runtime.config, &self.store)
    }

    fn preflight<'a>(
        &self,
        runtime: &'a LiveRuntime,
        headers: &HeaderMap,
        accept_x_api_key: bool,
    ) -> Result<(String, &'a AuthenticatedClient, OwnedSemaphorePermit), Box<Response<Body>>> {
        let request_id = Uuid::new_v4().to_string();
        if header_bytes(headers) > runtime.config.server.max_header_bytes {
            return Err(Box::new(metadata_authorization_error(
                MetadataAuthorizationError::HeadersTooLarge,
                &request_id,
            )));
        }
        let client = match runtime.authenticator.authorize_role_ref(
            headers,
            accept_x_api_key,
            ClientRole::Inference,
        ) {
            Ok(client) => client,
            Err(AuthError::Forbidden) => {
                return Err(Box::new(metadata_authorization_error(
                    MetadataAuthorizationError::Forbidden,
                    &request_id,
                )));
            }
            Err(AuthError::Missing | AuthError::Invalid) => {
                return Err(Box::new(metadata_authorization_error(
                    MetadataAuthorizationError::Unauthorized,
                    &request_id,
                )));
            }
        };
        if !runtime.rate_limiters.allow(&client.name) {
            return Err(Box::new(rate_limit_response(
                "authenticated client request rate limit exceeded",
                "rate_limit_exceeded",
                &request_id,
            )));
        }
        let permit = match Arc::clone(&runtime.inbound_permits).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                return Err(Box::new(rate_limit_response(
                    "authenticated request concurrency limit exceeded",
                    "request_concurrency_limit",
                    &request_id,
                )));
            }
        };
        Ok((request_id, client, permit))
    }

    async fn handle_authorized_inference(
        &self,
        runtime: &LiveRuntime,
        client: &AuthenticatedClient,
        headers: &HeaderMap,
        bytes: Bytes,
        protocol: InboundProtocol,
        request_id: &str,
    ) -> Response<Body> {
        let started_at = Instant::now();
        let request = match GatewayRequest::parse_for_protocol(&bytes, protocol) {
            Ok(request) => request,
            Err(error) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &error.to_string(),
                    "invalid_request_error",
                    "invalid_request",
                    request_id,
                );
            }
        };
        let privacy = match PrivacyDirective::from_headers(headers) {
            Ok(privacy) => privacy,
            Err(error) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &error.to_string(),
                    "invalid_request_error",
                    "invalid_privacy_directive",
                    request_id,
                );
            }
        };
        let directives = match RequestDirectives::from_headers(headers) {
            Ok(directives) => directives,
            Err(error) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &error.to_string(),
                    "invalid_request_error",
                    "invalid_request_directive",
                    request_id,
                );
            }
        };

        let resolved_route = runtime.config.resolve_route_name(request.model());
        if !client.allows_route(resolved_route) {
            return error_response(
                StatusCode::FORBIDDEN,
                "client credential is not permitted to use this virtual route",
                "permission_error",
                "route_not_allowed",
                request_id,
            );
        }

        let effective_local_only =
            client.force_local_only || privacy == PrivacyDirective::LocalOnly;
        let plan = match runtime.config.route_plan_with_exclusions(
            request.model(),
            effective_local_only,
            &directives.exclude_targets,
        ) {
            Ok(plan) => plan,
            Err(error) => return route_error(error, request_id),
        };

        let ctx = DispatchContext {
            client,
            directives: &directives,
            request_id,
            started_at,
            skip_implicit_lease: false,
        };
        self.dispatch_route(runtime, &request, &plan, &ctx).await
    }
}

impl FabricGatewayService<FabricTransport> {
    pub fn from_config<E>(
        config: FabricConfig,
        environment: E,
    ) -> Result<Self, FabricGatewayServiceBuildError>
    where
        E: Environment + Send + Sync + 'static,
    {
        Self::from_config_with_reload(config, environment, None)
    }

    pub fn from_config_path<E>(
        config: FabricConfig,
        environment: E,
        config_path: PathBuf,
        dotenv_path: PathBuf,
    ) -> Result<Self, FabricGatewayServiceBuildError>
    where
        E: Environment + Send + Sync + 'static,
    {
        Self::from_config_with_reload(
            config,
            environment,
            Some(ReloadSource {
                config_path,
                dotenv_path,
            }),
        )
    }

    fn from_config_with_reload<E>(
        config: FabricConfig,
        environment: E,
        reload_source: Option<ReloadSource>,
    ) -> Result<Self, FabricGatewayServiceBuildError>
    where
        E: Environment + Send + Sync + 'static,
    {
        let provider_client = build_http_client().map_err(FabricTransportError::HttpClient)?;
        let local_client = build_local_http_client(
            config.local_ip_policy(),
            config.server.local_ca_cert_path.as_deref().map(Path::new),
        )?;
        let store = StateStore::open_configured(&config.server.state_db)?;
        let transport =
            FabricTransport::with_clients(local_client.clone(), provider_client.clone());
        Self::with_clients_and_store(
            config,
            environment,
            transport,
            local_client,
            provider_client,
            store,
            reload_source,
        )
    }
}

pub(super) fn restart_required_fields_changed(
    prev: &super::FabricServerConfig,
    next: &super::FabricServerConfig,
) -> bool {
    prev.host != next.host || prev.port != next.port || prev.state_db != next.state_db
}
