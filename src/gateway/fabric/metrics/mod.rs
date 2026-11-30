//! Bounded in-memory and live-snapshot Prometheus metrics for the v4 fabric runtime.

mod render;

use super::{FabricConfig, FallbackTrigger, PoolAdmissionState, ProviderAdmissionState};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

pub(super) const PROVIDER_RUNTIME: &str = "complete";

pub(super) const ADMISSION_STATES: [&str; 8] = [
    "admitted",
    "disabled",
    "incompatible",
    "busy",
    "unavailable",
    "unauthenticated",
    "budget_exhausted",
    "rate_limited",
];
pub(super) const RESPONSE_STATES: [&str; 5] = [
    "success",
    "rate_limited",
    "client_error",
    "server_error",
    "transport_error",
];
pub(super) const FALLBACK_STATES: [&str; 8] = [
    "busy",
    "unhealthy",
    "context_overflow",
    "incompatible",
    "rate_limited",
    "precommit_failure",
    "budget_exhausted",
    "unauthenticated",
];
pub(super) const PROBE_STATES: [&str; 8] = [
    "ready",
    "disabled",
    "incompatible",
    "busy",
    "unavailable",
    "unauthenticated",
    "budget_exhausted",
    "rate_limited",
];
pub(super) const POOL_ADMISSION_STATES: [&str; 8] = [
    "admitted",
    "disabled",
    "unhealthy",
    "incompatible",
    "busy",
    "context_overflow",
    "token_count_unavailable",
    "unauthenticated",
];
pub(super) const TOKEN_KINDS: [&str; 4] = ["input", "output", "cache_read", "cache_write"];

pub(super) const ROUTING_BUCKETS_SECONDS: [f64; 12] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

#[derive(Debug, Clone, Copy)]
pub(super) enum ProviderResponseOutcome {
    Success,
    RateLimited,
    ClientError,
    ServerError,
    TransportError,
}

impl ProviderResponseOutcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::RateLimited => "rate_limited",
            Self::ClientError => "client_error",
            Self::ServerError => "server_error",
            Self::TransportError => "transport_error",
        }
    }
}

pub(super) struct PoolCounters {
    pub(super) admissions: [AtomicU64; POOL_ADMISSION_STATES.len()],
    pub(super) fallbacks: [AtomicU64; FALLBACK_STATES.len()],
}

impl Default for PoolCounters {
    fn default() -> Self {
        Self {
            admissions: std::array::from_fn(|_| AtomicU64::new(0)),
            fallbacks: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

pub(super) struct ProviderCounters {
    pub(super) admissions: [AtomicU64; ADMISSION_STATES.len()],
    pub(super) responses: [AtomicU64; RESPONSE_STATES.len()],
    pub(super) fallbacks: [AtomicU64; FALLBACK_STATES.len()],
    pub(super) probes: [AtomicU64; PROBE_STATES.len()],
}

impl Default for ProviderCounters {
    fn default() -> Self {
        Self {
            admissions: std::array::from_fn(|_| AtomicU64::new(0)),
            responses: std::array::from_fn(|_| AtomicU64::new(0)),
            fallbacks: std::array::from_fn(|_| AtomicU64::new(0)),
            probes: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

pub(super) struct TokenCounters {
    pub(super) kinds: [AtomicU64; TOKEN_KINDS.len()],
}

impl Default for TokenCounters {
    fn default() -> Self {
        Self {
            kinds: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

/// Fixed-label, lock-free metrics keyed only by validated target names and closed enums.
pub(super) struct FabricMetrics {
    pub(super) pools: BTreeMap<String, PoolCounters>,
    pub(super) providers: BTreeMap<String, ProviderCounters>,
    pub(super) tokens: BTreeMap<String, TokenCounters>,
    pub(super) routing_buckets: [AtomicU64; ROUTING_BUCKETS_SECONDS.len()],
    pub(super) routing_count: AtomicU64,
    pub(super) routing_sum_nanos: AtomicU64,
}

impl FabricMetrics {
    pub(super) fn new(config: &FabricConfig) -> Self {
        let mut tokens = BTreeMap::new();
        for name in config.local_pools.keys() {
            tokens.insert(format!("pool:{name}"), TokenCounters::default());
        }
        for name in config.providers.keys() {
            tokens.insert(format!("provider:{name}"), TokenCounters::default());
        }
        Self {
            pools: config
                .local_pools
                .keys()
                .map(|name| (name.clone(), PoolCounters::default()))
                .collect(),
            providers: config
                .providers
                .keys()
                .map(|name| (name.clone(), ProviderCounters::default()))
                .collect(),
            tokens,
            routing_buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            routing_count: AtomicU64::new(0),
            routing_sum_nanos: AtomicU64::new(0),
        }
    }

    pub(super) fn record_pool_admitted(&self, pool: &str) {
        increment_target(&self.pools, pool, "admitted", &POOL_ADMISSION_STATES, |c| {
            &c.admissions
        });
    }

    pub(super) fn record_pool_rejected(&self, pool: &str, state: PoolAdmissionState) {
        increment_target(
            &self.pools,
            pool,
            pool_state_label(state),
            &POOL_ADMISSION_STATES,
            |c| &c.admissions,
        );
    }

    pub(super) fn record_pool_fallback(&self, pool: &str, trigger: FallbackTrigger) {
        increment_target(
            &self.pools,
            pool,
            fallback_trigger_label(trigger),
            &FALLBACK_STATES,
            |c| &c.fallbacks,
        );
    }

    pub(super) fn record_routing_latency(&self, elapsed: Duration) {
        let seconds = elapsed.as_secs_f64();
        let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        self.routing_count.fetch_add(1, Ordering::Relaxed);
        self.routing_sum_nanos.fetch_add(nanos, Ordering::Relaxed);
        for (index, bound) in ROUTING_BUCKETS_SECONDS.iter().enumerate() {
            if seconds <= *bound {
                self.routing_buckets[index].fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn record_admitted(&self, provider: &str) {
        increment_target(
            &self.providers,
            provider,
            "admitted",
            &ADMISSION_STATES,
            |c| &c.admissions,
        );
    }

    pub(super) fn record_rejected(&self, provider: &str, state: ProviderAdmissionState) {
        increment_target(
            &self.providers,
            provider,
            provider_state(state),
            &ADMISSION_STATES,
            |c| &c.admissions,
        );
    }

    pub(super) fn record_response(&self, provider: &str, outcome: ProviderResponseOutcome) {
        increment_target(
            &self.providers,
            provider,
            outcome.as_str(),
            &RESPONSE_STATES,
            |c| &c.responses,
        );
    }

    pub(super) fn record_fallback(&self, provider: &str, trigger: FallbackTrigger) {
        increment_target(
            &self.providers,
            provider,
            fallback_trigger_label(trigger),
            &FALLBACK_STATES,
            |c| &c.fallbacks,
        );
    }

    pub(super) fn record_probe(&self, provider: &str, state: ProviderAdmissionState) {
        increment_target(
            &self.providers,
            provider,
            provider_state(state),
            &PROBE_STATES,
            |c| &c.probes,
        );
    }

    pub(crate) fn record_tokens(
        &self,
        target_key: &str,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
    ) {
        if let Some(counters) = self.tokens.get(target_key) {
            counters.kinds[0].fetch_add(input, Ordering::Relaxed);
            counters.kinds[1].fetch_add(output, Ordering::Relaxed);
            counters.kinds[2].fetch_add(cache_read, Ordering::Relaxed);
            counters.kinds[3].fetch_add(cache_write, Ordering::Relaxed);
        }
    }
}

fn increment_target<C>(
    targets: &BTreeMap<String, C>,
    target: &str,
    value: &'static str,
    labels: &[&'static str],
    family: impl FnOnce(&C) -> &[AtomicU64],
) {
    if let Some(counters) = targets.get(target)
        && let Some(index) = labels.iter().position(|candidate| *candidate == value)
    {
        family(counters)[index].fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) const fn pool_state_label(state: PoolAdmissionState) -> &'static str {
    match state {
        PoolAdmissionState::Ready => "admitted",
        PoolAdmissionState::Disabled => "disabled",
        PoolAdmissionState::Unhealthy => "unhealthy",
        PoolAdmissionState::Incompatible => "incompatible",
        PoolAdmissionState::Busy => "busy",
        PoolAdmissionState::ContextOverflow => "context_overflow",
        PoolAdmissionState::TokenCountUnavailable => "token_count_unavailable",
        PoolAdmissionState::Unauthenticated => "unauthenticated",
    }
}

pub(super) const fn provider_state(state: ProviderAdmissionState) -> &'static str {
    match state {
        ProviderAdmissionState::Ready => "ready",
        ProviderAdmissionState::Disabled => "disabled",
        ProviderAdmissionState::Incompatible => "incompatible",
        ProviderAdmissionState::Busy => "busy",
        ProviderAdmissionState::Unavailable => "unavailable",
        ProviderAdmissionState::Unauthenticated => "unauthenticated",
        ProviderAdmissionState::BudgetExhausted => "budget_exhausted",
        ProviderAdmissionState::RateLimited => "rate_limited",
    }
}

pub(super) const fn fallback_trigger_label(trigger: FallbackTrigger) -> &'static str {
    match trigger {
        FallbackTrigger::Busy => "busy",
        FallbackTrigger::Unhealthy => "unhealthy",
        FallbackTrigger::ContextOverflow => "context_overflow",
        FallbackTrigger::Incompatible => "incompatible",
        FallbackTrigger::RateLimited => "rate_limited",
        FallbackTrigger::PrecommitFailure => "precommit_failure",
        FallbackTrigger::BudgetExhausted => "budget_exhausted",
        FallbackTrigger::Unauthenticated => "unauthenticated",
    }
}
