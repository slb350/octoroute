//! Lazy, credential-isolated runtime registry for configured inference providers.

mod body;
mod credential;
mod readiness;
mod types;

#[cfg(test)]
mod mutation_tests;
#[cfg(test)]
mod tests;

use body::{build_anthropic_native_body, build_open_ai_body, build_open_ai_responses_body};
use credential::{CachedCredential, ProviderCredentialSource};
use readiness::CachedReadiness;

pub use body::{ProviderRegistryBuildError, ProviderRequestError};
pub(super) use readiness::authorize_http;
pub(super) use types::{
    HttpProviderDispatch, ProviderDispatch, ProviderDispatchHeaders, ProviderHttpAdapter,
    is_upstream_credential_rejection,
};
pub use types::{ProviderAdmissionOutcome, ProviderAdmissionState, ProviderLease};

use super::{
    ProviderConfig, ProviderCredentialConfig, ProviderProfile, ProviderProtocol,
    ProviderRuntimeConfig, ReasoningEffort, anthropic,
    codex::{self, ChildEnvironment},
    metrics::FabricMetrics,
    queue::{PrioritySemaphore, RoutePriority},
    transport::UpstreamDeadlines,
};
use crate::gateway::{
    env::Environment,
    http_client::endpoint_url,
    request::{GatewayRequest, InboundProtocol},
};
use axum::http::StatusCode;
use reqwest::{Client, Url};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;

const CHAT_COMPLETIONS_PATH: &str = "chat/completions";
const RESPONSES_PATH: &str = "responses";
const ANTHROPIC_MESSAGES_PATH: &str = "messages";
const MODELS_PATH: &str = "models";

/// Runtime providers keyed only by validated configuration names.
pub struct ProviderRegistry {
    providers: BTreeMap<String, ProviderRuntime>,
}

enum ProviderRuntime {
    Disabled { metrics: Arc<FabricMetrics> },
    Http(Box<HttpProvider>),
    Codex(Box<CodexProvider>),
    ExternalManaged(Box<ExternalManagedProvider>),
}

struct HttpProvider {
    config: ProviderConfig,
    protocol: ProviderProtocol,
    request_url: Url,
    models_url: Url,
    credential: CachedCredential,
    client: Client,
    permits: PrioritySemaphore,
    readiness: Mutex<CachedReadiness>,
    metrics: Arc<FabricMetrics>,
}

struct CodexProvider {
    config: ProviderConfig,
    executable: PathBuf,
    environment: ChildEnvironment,
    permits: PrioritySemaphore,
    readiness: Mutex<CachedReadiness>,
    metrics: Arc<FabricMetrics>,
}

struct ExternalManagedProvider {
    config: ProviderConfig,
    metrics: Arc<FabricMetrics>,
}

impl ProviderRegistry {
    pub(super) async fn record_dispatch_failure(&self, provider: &str, status: Option<StatusCode>) {
        match self.providers.get(provider) {
            Some(ProviderRuntime::Http(provider)) => provider.invalidate_readiness(status).await,
            Some(ProviderRuntime::Codex(provider)) => provider.invalidate_readiness(status).await,
            Some(ProviderRuntime::Disabled { .. } | ProviderRuntime::ExternalManaged(_)) | None => {
            }
        }
    }

    pub(super) fn new(
        configs: &BTreeMap<String, ProviderConfig>,
        environment: Arc<dyn Environment + Send + Sync>,
        metrics: Arc<FabricMetrics>,
        client: Client,
    ) -> Result<Self, ProviderRegistryBuildError> {
        let codex_environment = ChildEnvironment::current();
        let mut providers = BTreeMap::new();
        for (name, config) in configs {
            let runtime = if !config.enabled {
                ProviderRuntime::Disabled {
                    metrics: Arc::clone(&metrics),
                }
            } else {
                match &config.runtime {
                    ProviderRuntimeConfig::Http {
                        endpoint,
                        protocol,
                        credential,
                    } => ProviderRuntime::Http(Box::new(HttpProvider::new(
                        config,
                        endpoint,
                        *protocol,
                        credential,
                        Arc::clone(&environment),
                        client.clone(),
                        Arc::clone(&metrics),
                    )?)),
                    ProviderRuntimeConfig::CodexCli { executable } => {
                        ProviderRuntime::Codex(Box::new(CodexProvider::new(
                            config,
                            executable,
                            codex_environment.clone(),
                            Arc::clone(&metrics),
                        )))
                    }
                    ProviderRuntimeConfig::ExternalManaged => {
                        ProviderRuntime::ExternalManaged(Box::new(ExternalManagedProvider {
                            config: config.clone(),
                            metrics: Arc::clone(&metrics),
                        }))
                    }
                }
            };
            providers.insert(name.clone(), runtime);
        }
        Ok(Self { providers })
    }

    /// Snapshot live in-flight turn count for one provider.
    pub(crate) fn in_flight(&self, name: &str) -> usize {
        match self.providers.get(name) {
            Some(ProviderRuntime::Http(provider)) => provider.permits.in_flight(),
            Some(ProviderRuntime::Codex(provider)) => provider.permits.in_flight(),
            _ => 0,
        }
    }

    /// Reserve and prepare one configured provider request.
    #[expect(
        clippy::too_many_arguments,
        reason = "provider admission carries protocol context, priority, queue override, session, and optional beta headers"
    )]
    pub(super) async fn try_admit(
        &self,
        name: &str,
        request: &GatewayRequest,
        route_reasoning_effort: ReasoningEffort,
        priority: RoutePriority,
        queue_timeout_override: Option<Duration>,
        session_id: Option<&str>,
        anthropic_beta: Option<&str>,
    ) -> Result<ProviderAdmissionOutcome, ProviderRequestError> {
        let Some(runtime) = self.providers.get(name) else {
            return Ok(ProviderAdmissionOutcome::Rejected(
                ProviderAdmissionState::Unavailable,
            ));
        };
        match runtime {
            ProviderRuntime::Disabled { .. } => Ok(ProviderAdmissionOutcome::Rejected(
                ProviderAdmissionState::Disabled,
            )),
            ProviderRuntime::ExternalManaged(_) => Ok(ProviderAdmissionOutcome::Rejected(
                ProviderAdmissionState::Incompatible,
            )),
            ProviderRuntime::Http(provider) => {
                provider
                    .try_admit(
                        request,
                        priority,
                        queue_timeout_override,
                        session_id,
                        anthropic_beta,
                    )
                    .await
            }
            ProviderRuntime::Codex(provider) => {
                provider
                    .try_admit(
                        request,
                        route_reasoning_effort,
                        priority,
                        queue_timeout_override,
                    )
                    .await
            }
        }
    }

    /// Run cached, bounded authentication/reachability probes concurrently.
    pub(super) async fn readiness(
        &self,
        reachable: &BTreeSet<String>,
    ) -> BTreeMap<String, ProviderAdmissionState> {
        let probes = self.readiness_targets(reachable).map(|(name, runtime)| {
            let name = name.clone();
            async move {
                let state = match runtime {
                    ProviderRuntime::Disabled { metrics } => {
                        metrics.record_probe(&name, ProviderAdmissionState::Disabled);
                        ProviderAdmissionState::Disabled
                    }
                    ProviderRuntime::Http(provider) => provider.readiness().await,
                    ProviderRuntime::Codex(provider) => provider.readiness().await,
                    ProviderRuntime::ExternalManaged(provider) => {
                        provider
                            .metrics
                            .record_probe(&provider.config.name, ProviderAdmissionState::Ready);
                        ProviderAdmissionState::Ready
                    }
                };
                (name, state)
            }
        });
        futures_util::future::join_all(probes)
            .await
            .into_iter()
            .collect()
    }

    fn readiness_targets<'a>(
        &'a self,
        reachable: &'a BTreeSet<String>,
    ) -> impl Iterator<Item = (&'a String, &'a ProviderRuntime)> {
        reachable
            .iter()
            .filter_map(|name| self.providers.get_key_value(name))
    }
}

impl HttpProvider {
    fn new(
        config: &ProviderConfig,
        endpoint: &Url,
        protocol: ProviderProtocol,
        credential: &ProviderCredentialConfig,
        environment: Arc<dyn Environment + Send + Sync>,
        client: Client,
        metrics: Arc<FabricMetrics>,
    ) -> Result<Self, ProviderRegistryBuildError> {
        let path = match protocol {
            ProviderProtocol::OpenAi => CHAT_COMPLETIONS_PATH,
            ProviderProtocol::OpenAiResponses => RESPONSES_PATH,
            ProviderProtocol::Anthropic => ANTHROPIC_MESSAGES_PATH,
        };
        let request_url = endpoint_url(endpoint, path).ok_or_else(|| invalid_provider(config))?;
        let models_url =
            endpoint_url(endpoint, MODELS_PATH).ok_or_else(|| invalid_provider(config))?;
        let credential = match credential {
            ProviderCredentialConfig::Environment(name) => ProviderCredentialSource::Environment {
                name: name.clone(),
                environment,
            },
            ProviderCredentialConfig::Command(command) => ProviderCredentialSource::Command {
                command: command.clone(),
                environment: ChildEnvironment::current(),
            },
        };
        Ok(Self {
            config: config.clone(),
            protocol,
            request_url,
            models_url,
            credential: CachedCredential::new(credential),
            client,
            permits: PrioritySemaphore::new(config.max_in_flight, config.max_queue_depth),
            readiness: Mutex::new(CachedReadiness::default()),
            metrics,
        })
    }

    async fn try_admit(
        &self,
        request: &GatewayRequest,
        priority: RoutePriority,
        queue_timeout_override: Option<Duration>,
        session_id: Option<&str>,
        anthropic_beta: Option<&str>,
    ) -> Result<ProviderAdmissionOutcome, ProviderRequestError> {
        // Check wire-protocol and profile compatibility before taking a queue slot
        // or resolving credentials.
        let adapter = match (request.protocol(), self.protocol) {
            (InboundProtocol::ChatCompletions, ProviderProtocol::OpenAi) => {
                ProviderHttpAdapter::Passthrough(ProviderProtocol::OpenAi)
            }
            (InboundProtocol::ChatCompletions, ProviderProtocol::Anthropic) => {
                ProviderHttpAdapter::AnthropicTranslate {
                    stream: request.is_stream(),
                }
            }
            (InboundProtocol::AnthropicMessages, ProviderProtocol::Anthropic) => {
                ProviderHttpAdapter::Passthrough(ProviderProtocol::Anthropic)
            }
            (InboundProtocol::OpenAiResponses, ProviderProtocol::OpenAiResponses) => {
                ProviderHttpAdapter::Passthrough(ProviderProtocol::OpenAiResponses)
            }
            _ => {
                return Ok(ProviderAdmissionOutcome::Rejected(
                    ProviderAdmissionState::Incompatible,
                ));
            }
        };
        let headers = match self.config.profile {
            ProviderProfile::Passthrough => ProviderDispatchHeaders::Default,
            ProviderProfile::OpenRouterAuto => ProviderDispatchHeaders::OpenRouterAuto,
            ProviderProfile::OpenCodeGo => {
                let Some(session_id) = session_id else {
                    return Ok(ProviderAdmissionOutcome::Rejected(
                        ProviderAdmissionState::Incompatible,
                    ));
                };
                ProviderDispatchHeaders::OpenCodeGo {
                    session_id: session_id.to_string(),
                }
            }
        };

        let timeout = queue_timeout_override
            .unwrap_or_else(|| Duration::from_millis(self.config.queue_timeout_ms));
        let permit = match self.permits.acquire(priority, timeout).await {
            Ok(permit) => permit,
            Err(_) => {
                return Ok(ProviderAdmissionOutcome::Rejected(
                    ProviderAdmissionState::Busy,
                ));
            }
        };

        let body = match adapter {
            ProviderHttpAdapter::Passthrough(ProviderProtocol::OpenAi) => {
                build_open_ai_body(&self.config, request)?
            }
            ProviderHttpAdapter::Passthrough(ProviderProtocol::Anthropic) => {
                build_anthropic_native_body(&self.config, request)?
            }
            ProviderHttpAdapter::Passthrough(ProviderProtocol::OpenAiResponses) => {
                build_open_ai_responses_body(&self.config, request)?
            }
            ProviderHttpAdapter::AnthropicTranslate { .. } => {
                match anthropic::build_request(&self.config, request) {
                    Ok(request) => request.body,
                    Err(error) => return classify_anthropic_build_error(error),
                }
            }
        };

        let api_key = match self.credential.resolve().await {
            Ok(api_key) => api_key,
            Err(error) => {
                tracing::warn!(
                    provider = self.config.name.as_str(),
                    reason = error.code(),
                    "provider credential could not be resolved"
                );
                return Ok(ProviderAdmissionOutcome::Rejected(
                    ProviderAdmissionState::Unauthenticated,
                ));
            }
        };
        let forwarded_beta = matches!(
            adapter,
            ProviderHttpAdapter::Passthrough(ProviderProtocol::Anthropic)
        )
        .then_some(anthropic_beta)
        .flatten()
        .map(str::to_string);
        Ok(ProviderAdmissionOutcome::Admitted(Box::new(
            ProviderLease {
                provider: self.config.name.clone(),
                model: self.config.model.clone(),
                protocol_label: self.protocol.as_str(),
                dispatch: ProviderDispatch::Http(HttpProviderDispatch {
                    url: self.request_url.clone(),
                    model: self.config.model.clone(),
                    api_key,
                    body,
                    adapter,
                    headers,
                    anthropic_beta: forwarded_beta,
                }),
                deadlines: UpstreamDeadlines::new(
                    self.config.timeout_ms,
                    self.config.first_byte_timeout_ms,
                ),
                permit,
            },
        )))
    }
}

impl CodexProvider {
    fn new(
        config: &ProviderConfig,
        executable: &str,
        environment: ChildEnvironment,
        metrics: Arc<FabricMetrics>,
    ) -> Self {
        Self {
            config: config.clone(),
            executable: PathBuf::from(executable),
            environment,
            permits: PrioritySemaphore::new(config.max_in_flight, config.max_queue_depth),
            readiness: Mutex::new(CachedReadiness::default()),
            metrics,
        }
    }

    async fn try_admit(
        &self,
        request: &GatewayRequest,
        route_reasoning_effort: ReasoningEffort,
        priority: RoutePriority,
        queue_timeout_override: Option<Duration>,
    ) -> Result<ProviderAdmissionOutcome, ProviderRequestError> {
        if request.protocol() != InboundProtocol::ChatCompletions {
            return Ok(ProviderAdmissionOutcome::Rejected(
                ProviderAdmissionState::Incompatible,
            ));
        }
        let timeout = queue_timeout_override
            .unwrap_or_else(|| Duration::from_millis(self.config.queue_timeout_ms));
        let permit = match self.permits.acquire(priority, timeout).await {
            Ok(permit) => permit,
            Err(_) => {
                return Ok(ProviderAdmissionOutcome::Rejected(
                    ProviderAdmissionState::Busy,
                ));
            }
        };
        let request = match codex::build_request(
            &self.config,
            &self.executable,
            request,
            route_reasoning_effort,
            self.environment.clone(),
        ) {
            Ok(request) => request,
            Err(error) => return classify_codex_build_error(error),
        };
        Ok(ProviderAdmissionOutcome::Admitted(Box::new(
            ProviderLease {
                provider: self.config.name.clone(),
                model: self.config.model.clone(),
                protocol_label: "codex_cli",
                dispatch: ProviderDispatch::Codex(request),
                deadlines: UpstreamDeadlines::new(
                    self.config.timeout_ms,
                    self.config.first_byte_timeout_ms,
                ),
                permit,
            },
        )))
    }
}

fn classify_anthropic_build_error(
    error: anthropic::AnthropicAdapterError,
) -> Result<ProviderAdmissionOutcome, ProviderRequestError> {
    if error.is_incompatible() {
        Ok(ProviderAdmissionOutcome::Rejected(
            ProviderAdmissionState::Incompatible,
        ))
    } else {
        Err(ProviderRequestError::Anthropic)
    }
}

fn classify_codex_build_error(
    error: codex::CodexAdapterError,
) -> Result<ProviderAdmissionOutcome, ProviderRequestError> {
    if error.is_incompatible() {
        Ok(ProviderAdmissionOutcome::Rejected(
            ProviderAdmissionState::Incompatible,
        ))
    } else {
        Err(ProviderRequestError::Codex)
    }
}

fn invalid_provider(config: &ProviderConfig) -> ProviderRegistryBuildError {
    ProviderRegistryBuildError::InvalidProvider {
        provider: config.name.clone(),
    }
}
