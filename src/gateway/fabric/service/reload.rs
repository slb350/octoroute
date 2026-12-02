//! Hot configuration reload and readiness snapshot entrypoints for [`FabricGatewayService`].

use super::runtime::{LiveRuntime, build_live_runtime, fresh_readiness_snapshot};
use super::{
    FabricGatewayService, FabricGatewayServiceBuildError, FabricReadiness, FabricUpstreamTransport,
    ReloadError,
};
use crate::gateway::{
    env::{DotenvEnvironment, Environment, ProcessEnvironment},
    fabric::{
        FabricConfig, FabricServerConfig, PoolAdmissionState, net_guard::build_local_http_client,
    },
};
use futures_util::future::join_all;
use std::{path::Path, sync::Arc, time::Instant};

impl<T> FabricGatewayService<T>
where
    T: FabricUpstreamTransport,
{
    pub(super) fn runtime(&self) -> Arc<LiveRuntime> {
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
        let prev = self.runtime();
        let next = build_live_runtime(
            config,
            Arc::new(environment),
            local_client,
            self.provider_client.clone(),
            &self.store,
            Some(&prev),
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
}

pub(super) fn restart_required_fields_changed(
    prev: &FabricServerConfig,
    next: &FabricServerConfig,
) -> bool {
    prev.host != next.host || prev.port != next.port || prev.state_db != next.state_db
}
