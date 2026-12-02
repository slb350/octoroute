//! Fail-closed validation of the OpenAI request fields this adapter reads.

use crate::gateway::fabric::anthropic::AnthropicAdapterError;
use serde_json::{Map, Value};

pub(super) fn reject_unsupported_request_fields(
    source: &Map<String, Value>,
) -> Result<(), AnthropicAdapterError> {
    if source
        .get("n")
        .filter(|value| !value.is_null())
        .is_some_and(|value| value.as_u64() != Some(1))
        || source
            .get("modalities")
            .filter(|value| !value.is_null())
            .is_some_and(|value| {
                value
                    .as_array()
                    .is_none_or(|values| values.iter().any(|value| value.as_str() != Some("text")))
            })
    {
        return Err(AnthropicAdapterError::Incompatible("request feature"));
    }
    if let Some(stream_options) = source
        .get("stream_options")
        .filter(|value| !value.is_null())
    {
        let options = stream_options
            .as_object()
            .ok_or(AnthropicAdapterError::Incompatible("stream_options"))?;
        reject_unknown_keys(options, &["include_usage"], "stream_options field")?;
        if options
            .get("include_usage")
            .filter(|value| !value.is_null())
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(AnthropicAdapterError::Incompatible("stream_options"));
        }
    }
    reject_unknown_keys(source, &MAPPED_OPEN_AI_FIELDS, "request feature")
}

/// Reject any key the adapter does not read, at whatever nesting level.
///
/// The top-level allowlist alone cannot keep the fail-closed promise: a key
/// nested inside a message, a content block, a tool, or the `reasoning` object
/// is just as capable of changing what the caller asked for, and dropping it
/// silently hands back a plausible answer to a different request. A `null`
/// value carries no instruction, so it is ignored the way an absent key is.
pub(super) fn reject_unknown_keys(
    object: &Map<String, Value>,
    allowed: &[&str],
    context: &'static str,
) -> Result<(), AnthropicAdapterError> {
    if object
        .iter()
        .any(|(key, value)| !allowed.contains(&key.as_str()) && !value.is_null())
    {
        return Err(AnthropicAdapterError::Incompatible(context));
    }
    Ok(())
}

/// Validate `response_format` and translate `json_schema` into Anthropic's
/// `output_config`.
///
/// Anthropic `output_config.format` enforces strict schema decoding natively, so
/// `strict: true` or omitted/`null` maps cleanly while `strict: false` requests
/// non-strict decoding that cannot be guaranteed and fails closed.
pub(super) fn extract_output_config(
    source: &Map<String, Value>,
) -> Result<Option<Value>, AnthropicAdapterError> {
    let Some(response_format) = source
        .get("response_format")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let format_obj = response_format
        .as_object()
        .ok_or(AnthropicAdapterError::Incompatible("response_format"))?;
    match format_obj.get("type").and_then(Value::as_str) {
        Some("text") => {
            reject_unknown_keys(format_obj, &["type"], "response_format field")?;
            Ok(None)
        }
        Some("json_schema") => {
            reject_unknown_keys(
                format_obj,
                &["type", "json_schema"],
                "response_format field",
            )?;
            let js_obj = format_obj
                .get("json_schema")
                .and_then(Value::as_object)
                .ok_or(AnthropicAdapterError::Incompatible(
                    "response_format json_schema",
                ))?;
            reject_unknown_keys(
                js_obj,
                &["name", "description", "schema", "strict"],
                "json_schema field",
            )?;
            let _name = js_obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or(AnthropicAdapterError::Incompatible("json_schema name"))?;
            if js_obj
                .get("description")
                .filter(|value| !value.is_null())
                .is_some_and(|value| !value.is_string())
            {
                return Err(AnthropicAdapterError::Incompatible(
                    "json_schema description",
                ));
            }
            match js_obj.get("strict").filter(|value| !value.is_null()) {
                None | Some(Value::Bool(true)) => {}
                Some(_) => {
                    return Err(AnthropicAdapterError::Incompatible("json_schema strict"));
                }
            }
            let schema = js_obj
                .get("schema")
                .filter(|value| value.is_object())
                .ok_or(AnthropicAdapterError::Incompatible("json_schema schema"))?;
            Ok(Some(serde_json::json!({
                "format": {
                    "type": "json_schema",
                    "schema": schema.clone(),
                }
            })))
        }
        _ => Err(AnthropicAdapterError::Incompatible("response_format")),
    }
}

/// Every OpenAI request field this adapter understands.
///
/// An allowlist, deliberately. The contract is that a feature without a
/// verified mapping fails as `incompatible`, and a denylist of unmapped fields
/// cannot keep that promise: it accepts and silently drops whatever OpenAI adds
/// next, so a caller gets a plausible answer to a request that was quietly
/// altered. Failing closed instead sends the request to the next route step.
///
/// Adding a field here is a claim that `build_request` reads it, or that
/// dropping it cannot change what the caller receives.
const MAPPED_OPEN_AI_FIELDS: [&str; 18] = [
    // Translated into the Anthropic request.
    "model",
    "messages",
    "max_tokens",
    "max_completion_tokens",
    "stream",
    "stream_options",
    "stop",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning_effort",
    "reasoning",
    "temperature",
    "top_p",
    "top_k",
    // Recognized, and constrained to the single value that maps cleanly.
    "n",
    "modalities",
    "response_format",
];

/// Reject a `system` or `developer` turn that appears after conversation content.
///
/// Anthropic carries system text in a dedicated top-level field, so a mid-
/// conversation instruction cannot be represented in place. Hoisting it silently
/// promotes it to a global instruction and erases the turn boundary around it, so
/// the request fails closed to the next route step instead.
pub(super) fn reject_late_system_messages(
    source_messages: &[Value],
) -> Result<(), AnthropicAdapterError> {
    let mut saw_conversation = false;
    for message in source_messages {
        let role = message
            .as_object()
            .and_then(|message| message.get("role"))
            .and_then(Value::as_str)
            .ok_or(AnthropicAdapterError::Incompatible("message role"))?;
        match role {
            "system" | "developer" if saw_conversation => {
                return Err(AnthropicAdapterError::Incompatible(
                    "system message after conversation content",
                ));
            }
            "system" | "developer" => {}
            _ => saw_conversation = true,
        }
    }
    Ok(())
}
