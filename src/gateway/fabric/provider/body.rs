//! Provider request body construction, the OpenRouter Auto profile, and safe errors.

use crate::gateway::fabric::{OpenRouterCostTier, ProviderConfig, ProviderProfile};
use crate::gateway::request::{FieldOverride, GatewayRequest, GatewayRequestError};
use bytes::Bytes;
use serde_json::{Map, Number, Value};
use thiserror::Error;

const OPENROUTER_AUTO_PLUGIN: &str = "auto-router";
/// The Auto Router slug that reads per-request settings from another plugin id.
///
/// OpenRouter's Auto Router family is `openrouter/auto`,
/// `openrouter/auto-code`, and `openrouter/auto-beta`, and each slug reads
/// per-request settings only from its own plugin id: settings under the
/// other slug's id are "accepted but silently ignored" (Auto Router guide,
/// 2026-12-12). `openrouter/auto` and `openrouter/auto-code` answer to
/// `auto-router` while the beta channel answers to `auto-beta-router`
/// (`AutoRouterPlugin` and `AutoBetaRouterPlugin` in the OpenAPI spec pin
/// both ids). The profile must therefore write its server-owned entry under
/// the id the configured model actually reads: writing `auto-router` under
/// the beta slug silently leaves the request on the default, more expensive
/// routing policy with no error anywhere.
const OPENROUTER_AUTO_BETA_MODEL: &str = "openrouter/auto-beta";
const OPENROUTER_AUTO_BETA_PLUGIN: &str = "auto-beta-router";
/// OpenRouter's decisions router ids, the engine behind the Auto Router.
///
/// `decisions-router` is a documented alias of `jev-router`, and a
/// request-level `cost_tier` on this entry is documented to take precedence
/// over the `auto-router` entry's cost tier (Auto Code guide, 2026-12-12) and
/// to "replace the shared routing policy with that tier" (`JevRouterPlugin`
/// in the OpenAPI spec).
const OPENROUTER_DECISIONS_ROUTER_PLUGINS: [&str; 2] = ["jev-router", "decisions-router"];
const OPENROUTER_COST_TIER_FIELD: &str = "cost_tier";
/// Client-controlled decisions-router fields that override the Auto policy.
///
/// Besides `cost_tier`, the plugin's `models` list, its `allowed_models`
/// alias ("matching the auto-router field name", `JevRouterPlugin` in the
/// OpenAPI spec), and `excluded_models` narrow the router's candidates
/// exactly as the steering fields stripped from the Auto entry do (Jev Router
/// guide, 2026-12-13). Forwarding any of them would hand a client the same
/// override through the alias, so the profile removes them while the plugin's
/// other fields stay preserved like every other unknown plugin field.
const OPENROUTER_DECISIONS_ROUTER_STEERING_FIELDS: [&str; 4] = [
    OPENROUTER_COST_TIER_FIELD,
    "models",
    "allowed_models",
    "excluded_models",
];
/// The cost band Octoroute's Auto policy asks for, on the current parameter.
///
/// OpenRouter's API reference deprecates `cost_quality_tradeoff`, a 0-10
/// ceiling on which higher values favor cheaper models and whose default is
/// the 9 this profile has always written. It keeps models up to roughly the
/// 20th cost percentile. Its replacement `cost_tier` selects percentile bands,
/// and `low` is `[0, 20)`, so `low` carries the same policy onto the current
/// parameter. The API reference still lists `max` as `[80, 100]`, but the Auto
/// Router guide documents only `low`, `medium`, and `high` and says `xhigh`
/// and `max` are still accepted and route as `high`.
const OPENROUTER_COST_TIER: &str = "low";
/// Client-controlled Auto Router steering fields removed from the plugin.
///
/// The Auto policy is server-owned. `allowed_models` and `excluded_models`
/// narrow the models the router may select, `cost_quality_tradeoff` is the
/// deprecated cost knob, `enabled: false` switches the plugin off, and
/// `pin_model` reuses the model named by client-supplied conversation history.
/// The client `cost_tier` is overwritten with the server value. Any other
/// plugin field is preserved like every other unknown request field, except
/// the documented decisions-router fields that override the policy.
const OPENROUTER_CLIENT_STEERING_FIELDS: [&str; 5] = [
    "allowed_models",
    "excluded_models",
    "cost_quality_tradeoff",
    "enabled",
    "pin_model",
];

pub(super) fn build_open_ai_body(
    config: &ProviderConfig,
    request: &GatewayRequest,
) -> Result<Bytes, ProviderRequestError> {
    let object = request.body();
    let openrouter_plugins = if config.profile == ProviderProfile::OpenRouterAuto {
        Some(openrouter_auto_plugins(
            object.get("plugins"),
            config.cost_tier,
            &config.model,
        )?)
    } else {
        None
    };

    let mut overrides = Vec::with_capacity(4);
    // Only a provider explicitly configured for reasoning receives the field.
    // A route-wide default would send `reasoning_effort` to every OpenAI-protocol
    // model whether or not it accepts one, which mutates more than the model and
    // server-owned Auto policy.
    if let Some(effort) = config.reasoning_effort
        && !present(object, "reasoning_effort")
        && !present(object, "reasoning")
    {
        overrides.push(("reasoning_effort", FieldOverride::Str(effort.as_str())));
    }
    push_temperature_default(config, object, &mut overrides)?;
    if let Some(max_tokens) = config.max_tokens
        && !present(object, "max_tokens")
        && !present(object, "max_completion_tokens")
    {
        overrides.push(("max_tokens", FieldOverride::U32(max_tokens)));
    }
    if let Some(plugins) = openrouter_plugins.as_ref() {
        overrides.push(("plugins", FieldOverride::Value(plugins)));
    }

    Ok(request.body_bytes_for_model_with_overrides(&config.model, &overrides)?)
}

/// Apply provider-configured defaults on OpenAI Responses passthrough when omitted by the caller.
pub(super) fn build_open_ai_responses_body(
    config: &ProviderConfig,
    request: &GatewayRequest,
) -> Result<Bytes, ProviderRequestError> {
    let object = request.body();
    let reasoning_val = config
        .reasoning_effort
        .filter(|_| !present(object, "reasoning"))
        .map(|effort| serde_json::json!({"effort": effort.as_str()}));

    let mut overrides = Vec::with_capacity(3);
    if let Some(reasoning_val) = reasoning_val.as_ref() {
        overrides.push(("reasoning", FieldOverride::Value(reasoning_val)));
    }
    push_temperature_default(config, object, &mut overrides)?;
    if let Some(max_tokens) = config.max_tokens
        && !present(object, "max_output_tokens")
    {
        overrides.push(("max_output_tokens", FieldOverride::U32(max_tokens)));
    }

    Ok(request.body_bytes_for_model_with_overrides(&config.model, &overrides)?)
}

fn push_temperature_default(
    config: &ProviderConfig,
    object: &Map<String, Value>,
    overrides: &mut Vec<(&'static str, FieldOverride<'_>)>,
) -> Result<(), ProviderRequestError> {
    if let Some(temperature) = config.temperature
        && !present(object, "temperature")
    {
        let number = Number::from_f64(temperature).ok_or(ProviderRequestError::Serialization)?;
        overrides.push(("temperature", FieldOverride::Number(number)));
    }
    Ok(())
}

fn openrouter_auto_plugins(
    existing: Option<&Value>,
    cost_tier: Option<OpenRouterCostTier>,
    model: &str,
) -> Result<Value, ProviderRequestError> {
    let plugin_id = openrouter_auto_plugin_id(model);
    let mut plugins = match existing {
        None | Some(Value::Null) => Vec::with_capacity(1),
        Some(Value::Array(plugins)) => plugins.clone(),
        Some(_) => return Err(ProviderRequestError::InvalidOpenRouterPlugins),
    };

    let matching_index = {
        let mut matching = plugins.iter().enumerate().filter_map(|(index, plugin)| {
            plugin
                .as_object()
                .and_then(|plugin| plugin.get("id"))
                .and_then(Value::as_str)
                .filter(|id| *id == plugin_id)
                .map(|_| index)
        });
        let first = matching.next();
        if matching.next().is_some() {
            return Err(ProviderRequestError::InvalidOpenRouterPlugins);
        }
        first
    };

    let plugin = if let Some(index) = matching_index {
        plugins[index]
            .as_object_mut()
            .ok_or(ProviderRequestError::InvalidOpenRouterPlugins)?
    } else {
        plugins.push(Value::Object(Map::new()));
        plugins
            .last_mut()
            .and_then(Value::as_object_mut)
            .expect("the appended OpenRouter profile is an object")
    };
    plugin.insert("id".to_string(), Value::String(plugin_id.to_string()));
    plugin.insert(
        OPENROUTER_COST_TIER_FIELD.to_string(),
        Value::String(
            cost_tier
                .map_or(OPENROUTER_COST_TIER, OpenRouterCostTier::as_str)
                .to_string(),
        ),
    );
    for field in OPENROUTER_CLIENT_STEERING_FIELDS {
        plugin.remove(field);
    }
    // Decisions-router cost and model lists are documented overrides of the
    // policy the entry above just enforced, so they cannot survive either.
    for router in plugins.iter_mut().filter_map(Value::as_object_mut) {
        if router
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| OPENROUTER_DECISIONS_ROUTER_PLUGINS.contains(&id))
        {
            for field in OPENROUTER_DECISIONS_ROUTER_STEERING_FIELDS {
                router.remove(field);
            }
        }
    }
    Ok(Value::Array(plugins))
}

/// The plugin id the configured OpenRouter model reads Auto settings from.
///
/// Only the beta slug deviates; every other model, including the whole
/// `openrouter/auto` and `openrouter/auto-code` pair, reads `auto-router`.
fn openrouter_auto_plugin_id(model: &str) -> &'static str {
    if model == OPENROUTER_AUTO_BETA_MODEL {
        OPENROUTER_AUTO_BETA_PLUGIN
    } else {
        OPENROUTER_AUTO_PLUGIN
    }
}

fn present(body: &Map<String, Value>, field: &str) -> bool {
    body.get(field).is_some_and(|value| !value.is_null())
}

/// Patch only `model` (and supply configured `max_tokens` when omitted) on native `/v1/messages`.
pub(super) fn build_anthropic_native_body(
    config: &ProviderConfig,
    request: &GatewayRequest,
) -> Result<Bytes, ProviderRequestError> {
    Ok(request.body_bytes_for_model_with_max_tokens_default(&config.model, config.max_tokens)?)
}

/// Provider registry construction failures that never include credentials.
#[derive(Debug, Error)]
pub enum ProviderRegistryBuildError {
    #[error("configured provider `{provider}` cannot be constructed")]
    InvalidProvider { provider: String },
    #[error("could not build provider HTTP client")]
    HttpClient(#[source] reqwest::Error),
}

/// Safe provider request construction failures.
#[derive(Debug, Error)]
pub enum ProviderRequestError {
    #[error("invalid OpenRouter Auto plugins shape")]
    InvalidOpenRouterPlugins,
    #[error("could not serialize the provider request")]
    Serialization,
    #[error("Anthropic-compatible request translation failed")]
    Anthropic,
    #[error("Codex CLI request translation failed")]
    Codex,
    #[error(transparent)]
    Request(#[from] GatewayRequestError),
}

impl ProviderRequestError {
    pub(crate) fn is_client_error(&self) -> bool {
        matches!(
            self,
            Self::InvalidOpenRouterPlugins
                | Self::Request(
                    GatewayRequestError::Json { .. } | GatewayRequestError::Invalid { .. }
                )
        )
    }
}
