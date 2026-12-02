//! Runtime admission for local inference pools (llama.cpp, Strata, oMLX, OpenAI-compatible).

mod member;
mod types;

#[cfg(test)]
mod mutation_tests;

use member::{InputTokenError, Member, MemberState};
pub(crate) use types::LocalAdmitOptions;
pub use types::{LlamaCppPoolBuildError, PoolAdmissionOutcome, PoolAdmissionState, PoolLease};

/// Preferred alias for a local inference pool.
pub type LocalPool = LlamaCppPool;
/// Preferred alias for local pool build failures.
pub type LocalPoolBuildError = LlamaCppPoolBuildError;

use super::{
    LocalCapability, LocalPoolConfig, queue::PrioritySemaphore,
    resource_group::ResourceGroupRegistry, transport::UpstreamDeadlines,
};
use crate::gateway::{
    env::Environment,
    http_client::{LOCAL_CHAT_COMPLETIONS_PATH, LOCAL_MESSAGES_PATH, endpoint_url},
    request::{
        GatewayRequest, GatewayRequestError, InboundProtocol, RequestFeature,
        validate_destination_model,
    },
};
use bytes::Bytes;
use reqwest::{Client, Url};
use secrecy::ExposeSecret;
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Mutex;

const SLOTS_PATH: &str = "slots?fail_on_no_slot=1";
const INPUT_TOKENS_PATH: &str = "v1/chat/completions/input_tokens";
pub(super) const HEALTH_CACHE_TTL: Duration = Duration::from_secs(1);
pub(super) const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Independently admitted pool of equivalent local inference replicas.
#[derive(Clone)]
pub struct LlamaCppPool {
    inner: Arc<PoolInner>,
}

struct PoolInner {
    config: LocalPoolConfig,
    members: Vec<Member>,
    token_count_probe_body: Bytes,
    cursor: AtomicUsize,
}

struct RankedMember<'a> {
    index: usize,
    member: &'a Member,
    rank: (usize, usize, u8, u16, usize),
}

impl LlamaCppPool {
    #[cfg(test)]
    pub fn new(
        config: &LocalPoolConfig,
        environment: &(impl Environment + ?Sized),
    ) -> Result<Self, LlamaCppPoolBuildError> {
        Self::with_client_and_groups(
            config,
            environment,
            super::test_support::shared_http_client(),
            &ResourceGroupRegistry::default(),
        )
    }

    pub(crate) fn with_client_and_groups(
        config: &LocalPoolConfig,
        environment: &(impl Environment + ?Sized),
        client: Client,
        groups: &ResourceGroupRegistry,
    ) -> Result<Self, LlamaCppPoolBuildError> {
        let mut members = Vec::new();
        for member in config.members.iter().filter(|member| member.enabled) {
            let api_key = match member.api_key_env.as_deref() {
                Some(name) => {
                    let value = environment
                        .get(name)
                        .filter(|value| !value.expose_secret().is_empty())
                        .ok_or_else(|| LlamaCppPoolBuildError::MissingEnvironmentVariable {
                            member: member.name.clone(),
                            name: name.to_string(),
                        })?;
                    if !value
                        .expose_secret()
                        .bytes()
                        .all(|byte| (0x21..=0x7e).contains(&byte))
                    {
                        return Err(LlamaCppPoolBuildError::InvalidCredential {
                            member: member.name.clone(),
                        });
                    }
                    Some(value)
                }
                None => None,
            };
            let status_url = match config.status_path.as_deref() {
                Some(path) => Some(resolve(&member.base_url, path, &member.name)?),
                None => None,
            };
            let resource_group = member
                .resource_group
                .as_deref()
                .and_then(|name| groups.get(name))
                .cloned();
            members.push(Member {
                name: member.name.clone(),
                priority: member.priority,
                api_key,
                client: client.clone(),
                probe_mode: config.probe_mode,
                context_admission: config.context_admission,
                health_url: resolve(&member.base_url, &config.health_path, &member.name)?,
                status_url,
                slots_url: resolve(&member.base_url, SLOTS_PATH, &member.name)?,
                input_tokens_url: resolve(&member.base_url, INPUT_TOKENS_PATH, &member.name)?,
                chat_url: resolve(&member.base_url, LOCAL_CHAT_COMPLETIONS_PATH, &member.name)?,
                messages_url: resolve(&member.base_url, LOCAL_MESSAGES_PATH, &member.name)?,
                permits: PrioritySemaphore::new(member.max_in_flight, config.max_queue_depth),
                resource_group,
                #[cfg(test)]
                max_in_flight: member.max_in_flight,
                max_active_sessions: member.max_active_sessions,
                cached_health: Mutex::new(None),
                status_absent_until: Mutex::new(None),
                token_count_timeout: Duration::from_millis(config.token_count_timeout_ms),
            });
        }
        if members.is_empty() {
            return Err(LlamaCppPoolBuildError::NoEnabledMembers {
                pool: config.name.clone(),
            });
        }
        let token_count_probe_body = Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "model": config.model,
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .expect("the fixed readiness probe body serializes"),
        );
        Ok(Self {
            inner: Arc::new(PoolInner {
                config: config.clone(),
                members,
                token_count_probe_body,
                cursor: AtomicUsize::new(0),
            }),
        })
    }

    /// Pool configuration snapshot.
    pub(crate) fn config(&self) -> &LocalPoolConfig {
        &self.inner.config
    }

    #[cfg(test)]
    pub(crate) async fn mark_members_ready_for_test(&self) {
        for member in &self.inner.members {
            member.mark_ready_for_test().await;
        }
    }

    /// Total active in-flight turns across all members.
    pub(crate) fn in_flight(&self) -> usize {
        self.inner.members.iter().map(Member::in_flight).sum()
    }

    /// Select the best healthy member for an explicit lane lease (`POST /v1/leases`),
    /// preferring fewer active sessions and skipping members already at `max_active_sessions`.
    pub(crate) async fn select_member_for_lease(
        &self,
        active_member_sessions: &BTreeMap<String, usize>,
    ) -> Option<(String, Option<String>, usize)> {
        if !self.inner.config.enabled {
            return None;
        }
        for RankedMember { index, member, .. } in
            self.ranked_candidates(Some(active_member_sessions), true, true)
        {
            if matches!(
                member.availability_state().await,
                MemberState::Ready | MemberState::Busy
            ) {
                self.inner
                    .cursor
                    .store((index + 1) % self.inner.members.len(), Ordering::Relaxed);
                return Some((
                    member.name.clone(),
                    member.resource_group.as_ref().map(|g| g.name().to_string()),
                    member.max_active_sessions,
                ));
            }
        }
        None
    }

    /// Try every eligible member using default fail-fast options.
    pub async fn try_admit(
        &self,
        request: &GatewayRequest,
    ) -> Result<PoolAdmissionOutcome, GatewayRequestError> {
        self.try_admit_with_options(request, LocalAdmitOptions::default())
            .await
    }

    /// Admit a request respecting priority queueing, hardware groups, and optional session pinning.
    pub(crate) async fn try_admit_with_options(
        &self,
        request: &GatewayRequest,
        options: LocalAdmitOptions<'_>,
    ) -> Result<PoolAdmissionOutcome, GatewayRequestError> {
        if !self.inner.config.enabled {
            return Ok(PoolAdmissionOutcome::Rejected(PoolAdmissionState::Disabled));
        }
        if !request_is_compatible(request, &self.inner.config.capabilities) {
            return Ok(PoolAdmissionOutcome::Rejected(
                PoolAdmissionState::Incompatible,
            ));
        }

        let output_tokens =
            request.output_token_budget(self.inner.config.default_max_output_tokens)?;
        if u64::from(output_tokens) + u64::from(self.inner.config.context_safety_tokens)
            >= u64::from(self.inner.config.context_window)
        {
            return Ok(PoolAdmissionOutcome::Rejected(
                PoolAdmissionState::ContextOverflow,
            ));
        }

        validate_destination_model(&self.inner.config.model)?;
        let queue_timeout = options
            .queue_timeout_override
            .unwrap_or_else(|| Duration::from_millis(self.inner.config.queue_timeout_ms));
        let include_busy = !queue_timeout.is_zero();

        let candidates = match (options.pinned_member, options.allow_replica_failover) {
            (Some(pinned), false) => {
                let Some((index, member)) = self
                    .inner
                    .members
                    .iter()
                    .enumerate()
                    .find(|(_, m)| m.name == pinned)
                else {
                    return Ok(PoolAdmissionOutcome::Rejected(
                        PoolAdmissionState::Unhealthy,
                    ));
                };
                vec![RankedMember {
                    index,
                    member,
                    rank: (0, 0, 0, 0, 0),
                }]
            }
            (Some(pinned), true) => {
                let mut list = self.ranked_candidates(None, false, include_busy);
                list.sort_by_key(|c| (c.member.name != pinned, c.rank));
                list
            }
            (None, _) => {
                self.ranked_candidates(options.active_member_sessions, false, include_busy)
            }
        };

        if candidates.is_empty() {
            return Ok(PoolAdmissionOutcome::Rejected(PoolAdmissionState::Busy));
        }

        // Defer JSON serialization until a member actually passes permit and health/slot checks,
        // then reuse the exact same Bytes for token counting and inference dispatch.
        let mut serialized_body: Option<Bytes> = None;
        let mut degraded = Degradations::default();
        for RankedMember { index, member, .. } in candidates {
            let permits = match member
                .acquire_permits(options.priority, queue_timeout)
                .await
            {
                Some(permits) => permits,
                None => {
                    degraded.busy = true;
                    continue;
                }
            };
            match member.availability_state().await {
                MemberState::Busy => {
                    degraded.busy = true;
                    continue;
                }
                MemberState::Unhealthy => continue,
                MemberState::Unauthenticated => {
                    return Ok(PoolAdmissionOutcome::Rejected(
                        PoolAdmissionState::Unauthenticated,
                    ));
                }
                MemberState::Ready => {}
            }
            let request_body = match &serialized_body {
                Some(bytes) => bytes.clone(),
                None => {
                    let bytes = self.request_body(request)?;
                    serialized_body = Some(bytes.clone());
                    bytes
                }
            };
            let input_tokens = match member
                .input_tokens(request_body.clone(), request.protocol())
                .await
            {
                Ok(input_tokens) => input_tokens,
                Err(InputTokenError::Transport) => continue,
                Err(InputTokenError::Unsupported) => {
                    degraded.token_count_unavailable = true;
                    continue;
                }
                Err(InputTokenError::Busy) => {
                    degraded.busy = true;
                    continue;
                }
                Err(InputTokenError::Unauthenticated) => {
                    return Ok(PoolAdmissionOutcome::Rejected(
                        PoolAdmissionState::Unauthenticated,
                    ));
                }
                Err(InputTokenError::RequestRejected) => {
                    return Ok(PoolAdmissionOutcome::Rejected(
                        PoolAdmissionState::Incompatible,
                    ));
                }
            };
            let used_context = u64::from(input_tokens)
                + u64::from(output_tokens)
                + u64::from(self.inner.config.context_safety_tokens);
            if used_context > u64::from(self.inner.config.context_window) {
                return Ok(PoolAdmissionOutcome::Rejected(
                    PoolAdmissionState::ContextOverflow,
                ));
            }

            member.mark_loaded_model(&self.inner.config.model);
            self.inner
                .cursor
                .store((index + 1) % self.inner.members.len(), Ordering::Relaxed);
            let protocol = request.protocol();
            let target_url = if protocol == InboundProtocol::AnthropicMessages {
                member.messages_url.clone()
            } else {
                member.chat_url.clone()
            };
            let anthropic_beta = (protocol == InboundProtocol::AnthropicMessages)
                .then_some(options.anthropic_beta)
                .flatten()
                .map(str::to_string);
            return Ok(PoolAdmissionOutcome::Admitted(Box::new(PoolLease {
                pool: self.inner.config.name.clone(),
                member: member.name.clone(),
                resource_group: member.resource_group.as_ref().map(|g| g.name().to_string()),
                model: self.inner.config.model.clone(),
                model_revision: self.inner.config.model_revision.clone(),
                client: member.client.clone(),
                chat_url: target_url,
                api_key: member.api_key.clone(),
                request_body,
                protocol,
                anthropic_beta,
                member_max_active_sessions: member.max_active_sessions,
                deadlines: UpstreamDeadlines::new(
                    self.inner.config.timeout_ms,
                    self.inner.config.first_byte_timeout_ms,
                ),
                permits,
            })));
        }

        Ok(PoolAdmissionOutcome::Rejected(degraded.state()))
    }

    pub async fn readiness_state(&self) -> PoolAdmissionState {
        if !self.inner.config.enabled {
            return PoolAdmissionState::Disabled;
        }
        let probe_body = self.token_count_probe_body();
        let mut degraded = Degradations::default();
        for RankedMember { member, .. } in self.candidates_with_busy() {
            if !member.immediately_available() {
                degraded.busy = true;
                continue;
            }
            match member.availability_state().await {
                MemberState::Ready => {
                    match member.token_count_readiness(probe_body.clone()).await {
                        PoolAdmissionState::Ready => return PoolAdmissionState::Ready,
                        PoolAdmissionState::Unauthenticated => degraded.unauthenticated = true,
                        PoolAdmissionState::Busy => degraded.busy = true,
                        PoolAdmissionState::TokenCountUnavailable => {
                            degraded.token_count_unavailable = true;
                        }
                        _ => {}
                    }
                }
                MemberState::Busy => degraded.busy = true,
                MemberState::Unhealthy => {}
                MemberState::Unauthenticated => degraded.unauthenticated = true,
            }
        }
        degraded.state()
    }

    fn request_body(&self, request: &GatewayRequest) -> Result<Bytes, GatewayRequestError> {
        if request.protocol() == InboundProtocol::AnthropicMessages {
            return request.body_bytes_for_model_with_max_tokens_default(
                &self.inner.config.model,
                Some(self.inner.config.default_max_output_tokens),
            );
        }
        if self
            .inner
            .config
            .capabilities
            .contains(&LocalCapability::Reasoning)
        {
            request.body_bytes_for_model_with_reasoning_default(
                &self.inner.config.model,
                self.inner.config.default_reasoning_effort.as_str(),
            )
        } else {
            request.body_bytes_for_model(&self.inner.config.model)
        }
    }

    fn token_count_probe_body(&self) -> Bytes {
        self.inner.token_count_probe_body.clone()
    }

    /// Snapshot load once; prefer lower in-flight / active-session load, warm loaded model on
    /// shared resource group, configured priority, and rotating cursor.
    fn ranked_candidates(
        &self,
        session_counts: Option<&BTreeMap<String, usize>>,
        lease_order: bool,
        include_busy: bool,
    ) -> Vec<RankedMember<'_>> {
        let count = self.inner.members.len();
        let cursor = self.inner.cursor.load(Ordering::Relaxed) % count;
        let model = self.inner.config.model.as_str();
        let mut candidates = self
            .inner
            .members
            .iter()
            .enumerate()
            .filter_map(|(index, member)| {
                if !include_busy && !member.immediately_available() {
                    return None;
                }
                let active_sessions = match session_counts {
                    Some(counts) => {
                        let current = counts.get(&member.name).copied().unwrap_or(0);
                        if current >= member.max_active_sessions {
                            return None;
                        }
                        current
                    }
                    None => 0,
                };
                let in_flight = member.in_flight();
                let model_cold = u8::from(!member.has_loaded_model(model));
                let rotation = (index + count - cursor) % count;
                let rank = if lease_order {
                    (
                        active_sessions,
                        in_flight,
                        model_cold,
                        member.priority,
                        rotation,
                    )
                } else {
                    (
                        in_flight,
                        active_sessions,
                        model_cold,
                        member.priority,
                        rotation,
                    )
                };
                Some(RankedMember {
                    index,
                    member,
                    rank,
                })
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable_by_key(|candidate| candidate.rank);
        candidates
    }

    #[cfg(test)]
    fn candidates(&self) -> Vec<RankedMember<'_>> {
        self.ranked_candidates(None, false, false)
    }

    fn candidates_with_busy(&self) -> Vec<RankedMember<'_>> {
        self.ranked_candidates(None, false, true)
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Degradations {
    unauthenticated: bool,
    busy: bool,
    token_count_unavailable: bool,
}

impl Degradations {
    const fn state(self) -> PoolAdmissionState {
        if self.unauthenticated {
            PoolAdmissionState::Unauthenticated
        } else if self.busy {
            PoolAdmissionState::Busy
        } else if self.token_count_unavailable {
            PoolAdmissionState::TokenCountUnavailable
        } else {
            PoolAdmissionState::Unhealthy
        }
    }
}

fn request_is_compatible(
    request: &GatewayRequest,
    supported: &std::collections::BTreeSet<LocalCapability>,
) -> bool {
    request.features().iter().all(|feature| match feature {
        RequestFeature::Capability(capability) => supported.contains(capability),
        RequestFeature::OpenRouterPlugins
        | RequestFeature::NonTextOutput
        | RequestFeature::UnsupportedContent => false,
    })
}

fn resolve(base: &Url, path: &str, member: &str) -> Result<Url, LlamaCppPoolBuildError> {
    let mut base = base.clone();
    if !base.path().ends_with('/') {
        let with_slash = format!("{}/", base.path());
        base.set_path(&with_slash);
    }
    endpoint_url(&base, path).ok_or_else(|| LlamaCppPoolBuildError::InvalidPath {
        member: member.to_string(),
        path: path.to_string(),
    })
}
