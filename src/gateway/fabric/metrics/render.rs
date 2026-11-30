//! Prometheus text exposition rendering for `FabricMetrics` and live SQLite state gauges.

use super::{
    ADMISSION_STATES, FALLBACK_STATES, FabricMetrics, POOL_ADMISSION_STATES, PROBE_STATES,
    PROVIDER_RUNTIME, RESPONSE_STATES, ROUTING_BUCKETS_SECONDS, TOKEN_KINDS, TokenCounters,
};
use crate::gateway::fabric::{
    FabricConfig, quota::evaluate_provider_budget, state::StateStore, time_util::now_epoch_secs,
    unknown_types,
};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::atomic::{AtomicU64, Ordering},
};

impl FabricMetrics {
    pub(crate) fn render(&self, config: &FabricConfig, store: &StateStore) -> String {
        let mut output = String::with_capacity(12_288);
        let _ = writeln!(
            output,
            "# HELP octoroute_fabric_runtime_info V4 inference-fabric runtime information.\n\
             # TYPE octoroute_fabric_runtime_info gauge\n\
             octoroute_fabric_runtime_info{{config_version=\"4\",provider_runtime=\"{PROVIDER_RUNTIME}\"}} 1\n\
             # HELP octoroute_fabric_pool_enabled Whether a configured local pool is enabled.\n\
             # TYPE octoroute_fabric_pool_enabled gauge"
        );
        for (name, pool) in &config.local_pools {
            let enabled = u8::from(pool.enabled);
            let _ = writeln!(
                output,
                "octoroute_fabric_pool_enabled{{pool=\"{name}\"}} {enabled}"
            );
        }
        output.push_str(
            "# HELP octoroute_fabric_provider_enabled Whether a configured provider is enabled.\n\
             # TYPE octoroute_fabric_provider_enabled gauge\n",
        );
        for (name, provider) in &config.providers {
            let enabled = u8::from(provider.enabled);
            let _ = writeln!(
                output,
                "octoroute_fabric_provider_enabled{{provider=\"{name}\"}} {enabled}"
            );
        }
        render_family(
            &mut output,
            "octoroute_fabric_pool_admissions_total",
            "Local pool admission decisions.",
            "pool",
            "state",
            &POOL_ADMISSION_STATES,
            &self.pools,
            |c| &c.admissions,
        );
        render_family(
            &mut output,
            "octoroute_fabric_pool_fallbacks_total",
            "Local pool spillovers to the next route step by closed policy trigger.",
            "pool",
            "trigger",
            &FALLBACK_STATES,
            &self.pools,
            |c| &c.fallbacks,
        );
        render_family(
            &mut output,
            "octoroute_fabric_provider_admissions_total",
            "Provider admission decisions.",
            "provider",
            "state",
            &ADMISSION_STATES,
            &self.providers,
            |c| &c.admissions,
        );
        render_family(
            &mut output,
            "octoroute_fabric_provider_responses_total",
            "Provider response outcomes before client commitment.",
            "provider",
            "outcome",
            &RESPONSE_STATES,
            &self.providers,
            |c| &c.responses,
        );
        render_family(
            &mut output,
            "octoroute_fabric_provider_fallbacks_total",
            "Provider fallbacks by closed policy trigger.",
            "provider",
            "trigger",
            &FALLBACK_STATES,
            &self.providers,
            |c| &c.fallbacks,
        );
        render_family(
            &mut output,
            "octoroute_fabric_provider_probes_total",
            "Bounded provider readiness probe outcomes.",
            "provider",
            "state",
            &PROBE_STATES,
            &self.providers,
            |c| &c.probes,
        );
        render_routing_histogram(&mut output, self);
        render_unknown_types(&mut output, &unknown_types::GLOBAL);
        render_tokens(&mut output, &self.tokens);
        render_live_state_gauges(&mut output, config, store);
        output
    }
}

fn render_tokens(output: &mut String, tokens: &BTreeMap<String, TokenCounters>) {
    render_family(
        output,
        "octoroute_fabric_tokens_total",
        "Observed and reported token totals by target and token kind.",
        "target",
        "kind",
        &TOKEN_KINDS,
        tokens,
        |c| &c.kinds,
    );
}

fn render_live_state_gauges(output: &mut String, config: &FabricConfig, store: &StateStore) {
    let now = now_epoch_secs();
    let active_sessions = store.active_lease_counts(now).unwrap_or_default();

    let evaluated: Vec<_> = store.with_control_cache(|cache| {
        config
            .providers
            .iter()
            .map(|(name, provider_cfg)| {
                let obs = cache.quota_windows(name);
                let cd = cache.active_provider_cooldown(name, now).cloned();
                let ov = cache.active_override(name, now).cloned();
                evaluate_provider_budget(provider_cfg, obs, cd, ov, now)
            })
            .collect()
    });

    output.push_str(
        "# HELP octoroute_fabric_provider_quota_used_pct Last observed subscription quota percentage used.\n\
         # TYPE octoroute_fabric_provider_quota_used_pct gauge\n",
    );
    for status in &evaluated {
        for window in &status.windows {
            if let Some(used) = window.used_pct {
                let _ = writeln!(
                    output,
                    "octoroute_fabric_provider_quota_used_pct{{provider=\"{}\",window=\"{}\"}} {used}",
                    status.provider, window.name
                );
            }
        }
    }

    output.push_str(
        "# HELP octoroute_fabric_provider_quota_cap_pct Effective admit cap percentage including active squeeze and overrides.\n\
         # TYPE octoroute_fabric_provider_quota_cap_pct gauge\n",
    );
    for status in &evaluated {
        for window in &status.windows {
            let _ = writeln!(
                output,
                "octoroute_fabric_provider_quota_cap_pct{{provider=\"{}\",window=\"{}\"}} {}",
                status.provider, window.name, window.admit_cap_pct
            );
        }
    }

    output.push_str(
        "# HELP octoroute_fabric_provider_quota_stale Whether a provider's configured quota window is missing or stale (1 = stale).\n\
         # TYPE octoroute_fabric_provider_quota_stale gauge\n",
    );
    for status in &evaluated {
        let _ = writeln!(
            output,
            "octoroute_fabric_provider_quota_stale{{provider=\"{}\"}} {}",
            status.provider,
            u8::from(status.any_stale)
        );
    }

    output.push_str(
        "# HELP octoroute_fabric_provider_cooldown_active Whether a provider is in an active 429 cooldown (1 = active).\n\
         # TYPE octoroute_fabric_provider_cooldown_active gauge\n",
    );
    for status in &evaluated {
        let _ = writeln!(
            output,
            "octoroute_fabric_provider_cooldown_active{{provider=\"{}\"}} {}",
            status.provider,
            u8::from(status.cooldown.is_some())
        );
    }

    output.push_str(
        "# HELP octoroute_fabric_target_active_sessions Active pinned sessions/lanes by validated target.\n\
         # TYPE octoroute_fabric_target_active_sessions gauge\n",
    );
    for pool in config.local_pools.keys() {
        let key = format!("pool:{pool}");
        let count = active_sessions.get(&key).copied().unwrap_or(0);
        let _ = writeln!(
            output,
            "octoroute_fabric_target_active_sessions{{target=\"{key}\"}} {count}"
        );
    }
    for provider in config.providers.keys() {
        let key = format!("provider:{provider}");
        let count = active_sessions.get(&key).copied().unwrap_or(0);
        let _ = writeln!(
            output,
            "octoroute_fabric_target_active_sessions{{target=\"{key}\"}} {count}"
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "one closed-label Prometheus family is described by exactly these fields"
)]
fn render_family<C>(
    output: &mut String,
    metric: &str,
    help: &str,
    name_label: &str,
    value_label: &str,
    values: &[&'static str],
    targets: &BTreeMap<String, C>,
    family: impl Fn(&C) -> &[AtomicU64],
) {
    let _ = writeln!(output, "# HELP {metric} {help}\n# TYPE {metric} counter");
    for (name, counters) in targets {
        let series = family(counters);
        for (value, counter) in values.iter().zip(series) {
            let count = counter.load(Ordering::Relaxed);
            let _ = writeln!(
                output,
                "{metric}{{{name_label}=\"{name}\",{value_label}=\"{value}\"}} {count}"
            );
        }
    }
}

fn render_unknown_types(output: &mut String, counters: &unknown_types::Counters) {
    const METRIC: &str = "octoroute_fabric_unknown_upstream_types_total";
    let _ = writeln!(
        output,
        "# HELP {METRIC} Upstream content blocks, events, and deltas skipped as unrecognized.\n\
         # TYPE {METRIC} counter"
    );
    for adapter in unknown_types::Adapter::ALL {
        let _ = writeln!(
            output,
            "{METRIC}{{adapter=\"{}\"}} {}",
            adapter.as_str(),
            counters.count(adapter)
        );
    }
}

fn render_routing_histogram(output: &mut String, metrics: &FabricMetrics) {
    const METRIC: &str = "octoroute_fabric_routing_duration_seconds";
    let _ = writeln!(
        output,
        "# HELP {METRIC} Admission time for one route step, excluding its upstream call.\n\
         # TYPE {METRIC} histogram"
    );
    for (bound, counter) in ROUTING_BUCKETS_SECONDS.iter().zip(&metrics.routing_buckets) {
        let count = counter.load(Ordering::Relaxed);
        let _ = writeln!(output, "{METRIC}_bucket{{le=\"{bound}\"}} {count}");
    }
    let count = metrics.routing_count.load(Ordering::Relaxed);
    let sum = metrics.routing_sum_nanos.load(Ordering::Relaxed) as f64 / 1_000_000_000.0;
    let _ = writeln!(
        output,
        "{METRIC}_bucket{{le=\"+Inf\"}} {count}\n{METRIC}_sum {sum}\n{METRIC}_count {count}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::fabric::PoolAdmissionState;
    use std::time::Duration;

    fn config() -> FabricConfig {
        crate::gateway::fabric::test_support::example_config()
    }

    #[test]
    fn admission_and_latency_recorders_update_their_exact_series() {
        let config = config();
        let store = StateStore::in_memory().expect("memory store");
        let metrics = FabricMetrics::new(&config);

        metrics.record_pool_admitted("workers");
        metrics.record_pool_rejected("workers", PoolAdmissionState::Busy);
        metrics.record_admitted("zai");
        metrics.record_routing_latency(Duration::from_millis(250));
        metrics.record_tokens("provider:zai", 100, 40, 20, 0);

        let rendered = metrics.render(&config, &store);
        for expected in [
            "octoroute_fabric_runtime_info{config_version=\"4\",provider_runtime=\"complete\"} 1",
            "octoroute_fabric_pool_admissions_total{pool=\"workers\",state=\"admitted\"} 1",
            "octoroute_fabric_pool_admissions_total{pool=\"workers\",state=\"busy\"} 1",
            "octoroute_fabric_provider_admissions_total{provider=\"zai\",state=\"admitted\"} 1",
            "octoroute_fabric_tokens_total{target=\"provider:zai\",kind=\"input\"} 100",
            "octoroute_fabric_tokens_total{target=\"provider:zai\",kind=\"output\"} 40",
            "octoroute_fabric_routing_duration_seconds_bucket{le=\"0.1\"} 0",
            "octoroute_fabric_routing_duration_seconds_bucket{le=\"0.25\"} 1",
            "octoroute_fabric_routing_duration_seconds_sum 0.25",
            "octoroute_fabric_routing_duration_seconds_count 1",
            "# TYPE octoroute_fabric_unknown_upstream_types_total counter",
            "octoroute_fabric_unknown_upstream_types_total{adapter=\"anthropic\"} ",
            "# TYPE octoroute_fabric_provider_quota_used_pct gauge",
            "# TYPE octoroute_fabric_target_active_sessions gauge",
        ] {
            assert!(
                rendered.contains(expected),
                "missing `{expected}` in:\n{rendered}"
            );
        }
    }

    fn names_identifier(text: &str, identifier: &str) -> bool {
        let bytes = text.as_bytes();
        let is_identifier_byte = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
        text.match_indices(identifier).any(|(start, _)| {
            let before = start.checked_sub(1).map(|index| &bytes[index]);
            let after = bytes.get(start + identifier.len());
            !before.is_some_and(is_identifier_byte) && !after.is_some_and(is_identifier_byte)
        })
    }

    #[test]
    fn operator_references_name_every_rendered_metric_family() {
        let config = config();
        let store = StateStore::in_memory().expect("memory store");
        let rendered = FabricMetrics::new(&config).render(&config, &store);
        let families: Vec<&str> = rendered
            .lines()
            .filter_map(|line| line.strip_prefix("# TYPE "))
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        assert!(
            families.contains(&"octoroute_fabric_routing_duration_seconds"),
            "family parsing missed the histogram in:\n{rendered}"
        );

        for document in [
            "AGENTS.md",
            "docs/api-reference.md",
            "docs/observability.md",
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(document);
            let text = std::fs::read_to_string(&path).expect("readable operator reference");
            let missing: Vec<&str> = families
                .iter()
                .copied()
                .filter(|family| !names_identifier(&text, family))
                .collect();
            assert!(missing.is_empty(), "{document} does not name {missing:?}");
        }
    }
}
