//! Reloadable live runtime construction, background pollers, bounded body reading, and errors.

use super::responses::resolve_secret;
use crate::gateway::{
    auth::{ClientAuthenticator, ResolvedClientCredential},
    env::Environment,
    fabric::{
        FabricConfig, FabricConfigError, FabricTransportError, LlamaCppPool,
        LlamaCppPoolBuildError, PoolAdmissionState, ProviderAdmissionState, ProviderRegistry,
        ProviderRegistryBuildError, RouteTarget,
        codex::ChildEnvironment,
        http_support::{ClientRateLimiters, error_response},
        metrics::FabricMetrics,
        net_guard::LocalClientBuildError,
        quota::run_quota_command,
        resource_group::ResourceGroupRegistry,
        state::{StateStore, StateStoreError},
        time_util::now_epoch_secs,
    },
};
use axum::{
    body::{Body, Bytes},
    http::{Response, StatusCode},
};
use bytes::BytesMut;
use futures_util::StreamExt;
use reqwest::Client;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::sync::{Semaphore, watch};

pub(super) const READINESS_SNAPSHOT_TTL: Duration = Duration::from_secs(5);

/// Atomically swappable live runtime built from one validated [`FabricConfig`].
pub(super) struct LiveRuntime {
    pub(super) config: Arc<FabricConfig>,
    pub(super) authenticator: ClientAuthenticator,
    pub(super) rate_limiters: ClientRateLimiters,
    pub(super) resource_groups: ResourceGroupRegistry,
    pub(super) pools: BTreeMap<String, LlamaCppPool>,
    pub(super) providers: ProviderRegistry,
    pub(super) metrics: Arc<FabricMetrics>,
    pub(super) reachable_pools: BTreeSet<String>,
    pub(super) reachable_providers: BTreeSet<String>,
    pub(super) model_ids: Vec<String>,
    pub(super) inbound_permits: Arc<Semaphore>,
    _poller_stop: watch::Sender<bool>,
}

/// Optional filesystem reload target bound when running from a config file on disk.
#[derive(Clone)]
pub(super) struct ReloadSource {
    pub(super) config_path: PathBuf,
    pub(super) dotenv_path: PathBuf,
}

pub(super) fn build_live_runtime(
    config: FabricConfig,
    environment: Arc<dyn Environment + Send + Sync>,
    local_client: Client,
    provider_client: Client,
    store: &StateStore,
) -> Result<LiveRuntime, FabricGatewayServiceBuildError> {
    let mut credentials = Vec::with_capacity(config.server.clients.len());
    let mut rpm_pairs = Vec::with_capacity(config.server.clients.len());
    for client in &config.server.clients {
        let secret = resolve_secret(
            environment.as_ref(),
            "server.clients.api_key_env",
            &client.api_key_env,
        )?;
        let requests_per_minute = client
            .requests_per_minute
            .unwrap_or(config.server.requests_per_minute);
        rpm_pairs.push((client.name.clone(), requests_per_minute));
        credentials.push(ResolvedClientCredential {
            name: client.name.clone(),
            secret,
            role: client.role,
            allowed_routes: client.allowed_routes.clone(),
            force_local_only: client.force_local_only,
            requests_per_minute,
        });
    }

    let resource_groups = ResourceGroupRegistry::new(&config.resource_groups);
    let mut pools = BTreeMap::new();
    for (name, pool_config) in &config.local_pools {
        if !pool_config.enabled {
            continue;
        }
        let pool = LlamaCppPool::with_client_and_groups(
            pool_config,
            environment.as_ref(),
            local_client.clone(),
            &resource_groups,
        )
        .map_err(|source| FabricGatewayServiceBuildError::Pool {
            pool: name.clone(),
            source,
        })?;
        pools.insert(name.clone(), pool);
    }

    let metrics = Arc::new(FabricMetrics::new(&config));
    let providers = ProviderRegistry::new(
        &config.providers,
        environment,
        Arc::clone(&metrics),
        provider_client,
    )?;

    let mut reachable_pools = BTreeSet::new();
    let mut reachable_providers = BTreeSet::new();
    for target in config.routes.values().flat_map(|route| route.all_targets()) {
        match target {
            RouteTarget::LocalPool(name) => {
                reachable_pools.insert(name.clone());
            }
            RouteTarget::Provider(name) => {
                reachable_providers.insert(name.clone());
            }
        }
    }

    let mut model_ids = BTreeSet::from(["auto".to_string()]);
    model_ids.extend(config.routes.keys().cloned());

    let (poller_stop, poller_rx) = watch::channel(false);
    spawn_background_maintenance(&config, store.clone(), poller_rx);

    Ok(LiveRuntime {
        authenticator: ClientAuthenticator::new(credentials),
        rate_limiters: ClientRateLimiters::new(&rpm_pairs),
        inbound_permits: Arc::new(Semaphore::new(config.server.max_in_flight)),
        resource_groups,
        pools,
        providers,
        metrics,
        reachable_pools,
        reachable_providers,
        model_ids: model_ids.into_iter().collect(),
        config: Arc::new(config),
        _poller_stop: poller_stop,
    })
}

fn spawn_background_maintenance(
    config: &FabricConfig,
    store: StateStore,
    stop_rx: watch::Receiver<bool>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let child_env = ChildEnvironment::current();

    for provider in config.providers.values() {
        let Some(command) = provider.quota.command.clone() else {
            continue;
        };
        if !provider.enabled {
            continue;
        }
        let name = provider.name.clone();
        let interval = Duration::from_secs(provider.quota.poll_interval_s);
        let store = store.clone();
        let env = child_env.clone();
        let mut rx = stop_rx.clone();
        handle.spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    _ = ticker.tick() => {
                        if let Err(reason) = run_quota_command(&name, &command, &env, &store).await {
                            tracing::warn!(provider = name.as_str(), reason, "background quota_command failed");
                        }
                    }
                }
            }
        });
    }

    let retention_secs = i64::from(config.server.usage_retention_days).saturating_mul(86_400);
    let mut rx = stop_rx;
    handle.spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(3_600));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = rx.changed() => break,
                _ = ticker.tick() => {
                    let cutoff = now_epoch_secs().saturating_sub(retention_secs);
                    let prune_store = store.clone();
                    match tokio::task::spawn_blocking(move || prune_store.prune_usage_older_than(cutoff)).await {
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "could not prune expired usage ledger rows");
                        }
                        Err(error) => {
                            tracing::warn!(%error, "usage ledger pruning task failed");
                        }
                    }
                }
            }
        }
    });
}

/// Bounded v4 readiness snapshot.
#[derive(Debug, Clone)]
pub struct FabricReadiness {
    pub(super) pools: BTreeMap<String, PoolAdmissionState>,
    pub(super) providers: BTreeMap<String, ProviderAdmissionState>,
    pub(super) quota_stale: bool,
}

impl FabricReadiness {
    pub fn pools(&self) -> &BTreeMap<String, PoolAdmissionState> {
        &self.pools
    }

    pub fn providers(&self) -> &BTreeMap<String, ProviderAdmissionState> {
        &self.providers
    }

    pub fn is_ready(&self) -> bool {
        self.pools
            .values()
            .any(|state| *state == PoolAdmissionState::Ready)
            || self
                .providers
                .values()
                .any(|state| *state == ProviderAdmissionState::Ready)
    }

    pub fn is_degraded(&self) -> bool {
        let unready_pools = self.pools.values().any(|state| {
            !matches!(
                state,
                PoolAdmissionState::Ready | PoolAdmissionState::Busy | PoolAdmissionState::Disabled
            )
        });
        let unready_providers = self.providers.values().any(|state| {
            !matches!(
                state,
                ProviderAdmissionState::Ready
                    | ProviderAdmissionState::Busy
                    | ProviderAdmissionState::Disabled
            )
        });
        self.is_ready() && (unready_pools || unready_providers || self.quota_stale)
    }
}

pub(super) fn fresh_readiness_snapshot(
    cached: Option<&(Instant, FabricReadiness)>,
    now: Instant,
) -> Option<FabricReadiness> {
    cached
        .filter(|(probed_at, _)| now.saturating_duration_since(*probed_at) < READINESS_SNAPSHOT_TTL)
        .map(|(_, readiness)| readiness.clone())
}

pub(super) enum BodyReadError {
    TooLarge,
    Incomplete,
    Timeout,
}

pub(super) async fn read_bounded_body_before_deadline(
    body: Body,
    limit: usize,
    deadline: Duration,
) -> Result<Bytes, BodyReadError> {
    tokio::time::timeout(deadline, read_bounded_body(body, limit))
        .await
        .map_err(|_| BodyReadError::Timeout)?
}

pub(super) fn body_read_error_response(error: BodyReadError, request_id: &str) -> Response<Body> {
    let (status, message, code) = match error {
        BodyReadError::TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds the configured size limit",
            "request_too_large",
        ),
        BodyReadError::Incomplete => (
            StatusCode::BAD_REQUEST,
            "the request body could not be read to completion",
            "request_body_incomplete",
        ),
        BodyReadError::Timeout => (
            StatusCode::REQUEST_TIMEOUT,
            "the request body was not received before the configured deadline",
            "request_body_timeout",
        ),
    };
    error_response(status, message, "invalid_request_error", code, request_id)
}

pub(super) async fn read_bounded_body(body: Body, limit: usize) -> Result<Bytes, BodyReadError> {
    let mut stream = body.into_data_stream();
    let Some(first) = stream.next().await else {
        return Ok(Bytes::new());
    };
    let first = first.map_err(|_| BodyReadError::Incomplete)?;
    if first.len() > limit {
        return Err(BodyReadError::TooLarge);
    }

    let Some(second) = stream.next().await else {
        return Ok(first);
    };
    let second = second.map_err(|_| BodyReadError::Incomplete)?;
    let initial_len = first.len().saturating_add(second.len());
    if initial_len > limit {
        return Err(BodyReadError::TooLarge);
    }

    let mut buffer = BytesMut::with_capacity(initial_len);
    buffer.extend_from_slice(&first);
    buffer.extend_from_slice(&second);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyReadError::Incomplete)?;
        if buffer.len().saturating_add(chunk.len()) > limit {
            return Err(BodyReadError::TooLarge);
        }
        buffer.extend_from_slice(&chunk);
    }
    Ok(buffer.freeze())
}

/// Live configuration reload errors.
#[derive(Debug, Error)]
pub enum ReloadError {
    #[error("this service instance is not backed by a reloadable config file path")]
    NoConfigPath,
    #[error("could not read configuration file during reload")]
    ReadFile(#[source] std::io::Error),
    #[error(transparent)]
    Config(#[from] FabricConfigError),
    #[error("could not reload `.env`: {0}")]
    Dotenv(String),
    #[error(transparent)]
    Build(#[from] FabricGatewayServiceBuildError),
}

/// V4 runtime construction failures detected before binding the listener.
#[derive(Debug, Error)]
pub enum FabricGatewayServiceBuildError {
    #[error("environment variable `{name}` required by `{field}` is missing or empty")]
    MissingEnvironmentVariable { field: String, name: String },
    #[error("credential referenced by `{field}` must use visible ASCII without whitespace")]
    InvalidCredential { field: String },
    #[error("could not build local pool `{pool}`: {source}")]
    Pool {
        pool: String,
        #[source]
        source: LlamaCppPoolBuildError,
    },
    #[error(transparent)]
    LocalClient(#[from] LocalClientBuildError),
    #[error(transparent)]
    StateStore(#[from] StateStoreError),
    #[error(transparent)]
    ProviderRegistry(#[from] ProviderRegistryBuildError),
    #[error(transparent)]
    Transport(#[from] FabricTransportError),
}
