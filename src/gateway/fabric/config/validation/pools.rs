//! Resource-group and local-pool configuration validators.

use super::fields::{
    invalid, validate_env_name, validate_first_byte_timeout, validate_local_member_url,
    validate_model, validate_name, validate_positive_range, validate_relative_path,
    validate_revision, validate_u64_max, validate_url, validate_usize_max,
};
use super::{
    DEFAULT_CONTEXT_SAFETY_TOKENS, DEFAULT_MAX_OUTPUT_TOKENS, DEFAULT_MAX_QUEUE_DEPTH,
    DEFAULT_MEMBER_MAX_IN_FLIGHT, DEFAULT_PRIORITY, DEFAULT_QUEUE_TIMEOUT_MS,
    DEFAULT_TOKEN_COUNT_TIMEOUT_MS, DEFAULT_UPSTREAM_TIMEOUT_MS, MAX_CONCURRENCY, MAX_QUEUE_DEPTH,
    MAX_QUEUE_TIMEOUT_MS, MAX_TOKEN_COUNT_TIMEOUT_MS, MAX_UPSTREAM_TIMEOUT_MS, RawLocalPoolConfig,
    RawResourceGroupConfig,
};
use crate::gateway::fabric::{
    ContextAdmissionMode, FabricConfigError, LocalCapability, LocalMemberConfig, LocalPoolConfig,
    LocalProbeMode, ReasoningEffort, net_guard::LocalIpPolicy, resource_group::ResourceGroupConfig,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn validate_resource_groups(
    raw_groups: Vec<RawResourceGroupConfig>,
) -> Result<BTreeMap<String, ResourceGroupConfig>, FabricConfigError> {
    let mut groups = BTreeMap::new();
    for raw in raw_groups {
        validate_name("fabric.resource_groups.name", &raw.name)?;
        let max_in_flight = raw.max_in_flight.unwrap_or(1);
        validate_positive_range(
            "fabric.resource_groups.max_in_flight",
            max_in_flight,
            MAX_CONCURRENCY,
        )?;
        if let Some(max_sessions) = raw.max_active_sessions {
            validate_positive_range(
                "fabric.resource_groups.max_active_sessions",
                max_sessions,
                MAX_CONCURRENCY,
            )?;
        }
        let max_queue_depth = raw.max_queue_depth.unwrap_or(DEFAULT_MAX_QUEUE_DEPTH);
        validate_usize_max(
            "fabric.resource_groups.max_queue_depth",
            max_queue_depth,
            MAX_QUEUE_DEPTH,
        )?;
        let name = raw.name.clone();
        let group = ResourceGroupConfig {
            name: raw.name,
            max_in_flight,
            max_active_sessions: raw.max_active_sessions,
            max_queue_depth,
            prefer_loaded_model: raw.prefer_loaded_model.unwrap_or(true),
        };
        if groups.insert(name.clone(), group).is_some() {
            return Err(invalid(
                "fabric.resource_groups.name",
                format!("duplicate resource group `{name}`"),
            ));
        }
    }
    Ok(groups)
}

pub(super) fn validate_local_pools(
    raw_pools: Vec<RawLocalPoolConfig>,
    resource_groups: &BTreeMap<String, ResourceGroupConfig>,
    local_policy: &LocalIpPolicy,
) -> Result<BTreeMap<String, LocalPoolConfig>, FabricConfigError> {
    let mut pools = BTreeMap::new();
    for raw in raw_pools {
        validate_name("fabric.local_pools.name", &raw.name)?;
        validate_model("fabric.local_pools.model", &raw.model)?;
        validate_revision("fabric.local_pools.model_revision", &raw.model_revision)?;

        let context_admission = raw.context_admission.unwrap_or(match raw.probe_mode {
            LocalProbeMode::LlamaCpp => ContextAdmissionMode::Exact,
            LocalProbeMode::Strata | LocalProbeMode::Omlx | LocalProbeMode::OpenAiCompatible => {
                ContextAdmissionMode::Estimate
            }
        });
        if context_admission == ContextAdmissionMode::Exact
            && raw.probe_mode != LocalProbeMode::LlamaCpp
        {
            return Err(invalid(
                "fabric.local_pools.context_admission",
                "exact context admission requires probe_mode = `llama_cpp`",
            ));
        }

        let health_path = match raw.health_path.as_deref() {
            Some(path) => validate_relative_path("fabric.local_pools.health_path", path)?,
            None => match raw.probe_mode {
                LocalProbeMode::LlamaCpp | LocalProbeMode::Strata | LocalProbeMode::Omlx => {
                    "health".to_string()
                }
                LocalProbeMode::OpenAiCompatible => "v1/models".to_string(),
            },
        };
        let status_path = match raw.status_path.as_deref() {
            Some(path) => Some(validate_relative_path(
                "fabric.local_pools.status_path",
                path,
            )?),
            None => match raw.probe_mode {
                LocalProbeMode::Strata | LocalProbeMode::Omlx => Some("v1/status".to_string()),
                LocalProbeMode::LlamaCpp | LocalProbeMode::OpenAiCompatible => None,
            },
        };

        let context_safety_tokens = raw
            .context_safety_tokens
            .unwrap_or(DEFAULT_CONTEXT_SAFETY_TOKENS);
        let default_max_output_tokens = raw
            .default_max_output_tokens
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
        let timeout_ms = raw.timeout_ms.unwrap_or(DEFAULT_UPSTREAM_TIMEOUT_MS);
        let token_count_timeout_ms = raw
            .token_count_timeout_ms
            .unwrap_or(DEFAULT_TOKEN_COUNT_TIMEOUT_MS);
        let queue_timeout_ms = raw.queue_timeout_ms.unwrap_or(DEFAULT_QUEUE_TIMEOUT_MS);
        let max_queue_depth = raw.max_queue_depth.unwrap_or(DEFAULT_MAX_QUEUE_DEPTH);

        if raw.context_window == 0 {
            return Err(invalid(
                "fabric.local_pools.context_window",
                "must be greater than zero",
            ));
        }
        if context_safety_tokens >= raw.context_window {
            return Err(invalid(
                "fabric.local_pools.context_safety_tokens",
                "must be smaller than context_window",
            ));
        }
        let usable_context = raw.context_window - context_safety_tokens;
        if default_max_output_tokens == 0 || default_max_output_tokens >= usable_context {
            return Err(invalid(
                "fabric.local_pools.default_max_output_tokens",
                "must be positive and leave room for input",
            ));
        }
        validate_positive_range(
            "fabric.local_pools.timeout_ms",
            timeout_ms,
            MAX_UPSTREAM_TIMEOUT_MS,
        )?;
        validate_positive_range(
            "fabric.local_pools.token_count_timeout_ms",
            token_count_timeout_ms,
            MAX_TOKEN_COUNT_TIMEOUT_MS,
        )?;
        validate_first_byte_timeout(
            "fabric.local_pools.first_byte_timeout_ms",
            timeout_ms,
            raw.first_byte_timeout_ms,
        )?;
        validate_u64_max(
            "fabric.local_pools.queue_timeout_ms",
            queue_timeout_ms,
            MAX_QUEUE_TIMEOUT_MS,
        )?;
        validate_usize_max(
            "fabric.local_pools.max_queue_depth",
            max_queue_depth,
            MAX_QUEUE_DEPTH,
        )?;
        if !raw.capabilities.contains(&LocalCapability::Chat) {
            return Err(invalid(
                "fabric.local_pools.capabilities",
                "must include `chat`",
            ));
        }

        let mut member_names = BTreeSet::new();
        let mut members = Vec::with_capacity(raw.members.len());
        for member in raw.members {
            validate_name("fabric.local_pools.members.name", &member.name)?;
            if !member_names.insert(member.name.clone()) {
                return Err(invalid(
                    "fabric.local_pools.members.name",
                    format!("duplicate member `{}`", member.name),
                ));
            }
            let max_in_flight = member.max_in_flight.unwrap_or(DEFAULT_MEMBER_MAX_IN_FLIGHT);
            validate_positive_range(
                "fabric.local_pools.members.max_in_flight",
                max_in_flight,
                MAX_CONCURRENCY,
            )?;
            let max_active_sessions = member.max_active_sessions.unwrap_or(max_in_flight);
            validate_positive_range(
                "fabric.local_pools.members.max_active_sessions",
                max_active_sessions,
                MAX_CONCURRENCY,
            )?;
            if let Some(name) = member.api_key_env.as_deref() {
                validate_env_name("fabric.local_pools.members.api_key_env", name)?;
            }
            if let Some(group) = member.resource_group.as_deref() {
                validate_name("fabric.local_pools.members.resource_group", group)?;
                if !resource_groups.contains_key(group) {
                    return Err(invalid(
                        "fabric.local_pools.members.resource_group",
                        format!("unknown resource group `{group}`"),
                    ));
                }
            }
            let base_url = validate_url(
                "fabric.local_pools.members.base_url",
                &member.base_url,
                false,
            )?;
            validate_local_member_url(
                "fabric.local_pools.members.base_url",
                &base_url,
                local_policy,
            )?;
            members.push(LocalMemberConfig {
                name: member.name,
                enabled: member.enabled.unwrap_or(true),
                base_url,
                api_key_env: member.api_key_env,
                resource_group: member.resource_group,
                max_in_flight,
                max_active_sessions,
                priority: member.priority.unwrap_or(DEFAULT_PRIORITY),
            });
        }
        if members.is_empty() {
            return Err(invalid(
                "fabric.local_pools.members",
                "must include at least one member",
            ));
        }

        let name = raw.name.clone();
        let pool = LocalPoolConfig {
            name: raw.name,
            enabled: raw.enabled.unwrap_or(true),
            probe_mode: raw.probe_mode,
            health_path,
            status_path,
            context_admission,
            model: raw.model,
            model_revision: raw.model_revision,
            context_window: raw.context_window,
            context_safety_tokens,
            default_max_output_tokens,
            timeout_ms,
            token_count_timeout_ms,
            first_byte_timeout_ms: raw.first_byte_timeout_ms,
            queue_timeout_ms,
            max_queue_depth,
            capabilities: raw.capabilities,
            strategy: raw.strategy,
            default_reasoning_effort: raw
                .default_reasoning_effort
                .unwrap_or(ReasoningEffort::Medium),
            members,
        };
        if pools.insert(name.clone(), pool).is_some() {
            return Err(invalid(
                "fabric.local_pools.name",
                format!("duplicate pool `{name}`"),
            ));
        }
    }
    Ok(pools)
}
