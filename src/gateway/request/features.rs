//! Protocol-specific feature inference for local-pool compatibility checks.

use super::{InboundProtocol, RequestFeature};
use crate::gateway::fabric::LocalCapability;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

pub(super) fn infer_features(
    protocol: InboundProtocol,
    body: &Map<String, Value>,
) -> BTreeSet<RequestFeature> {
    match protocol {
        InboundProtocol::AnthropicMessages => infer_anthropic_features(body),
        InboundProtocol::ChatCompletions | InboundProtocol::OpenAiResponses => {
            infer_chat_features(body)
        }
    }
}

fn infer_chat_features(body: &Map<String, Value>) -> BTreeSet<RequestFeature> {
    let mut features = BTreeSet::from([RequestFeature::Capability(LocalCapability::Chat)]);

    if is_stream_true(body) {
        features.insert(RequestFeature::Capability(LocalCapability::Stream));
    }
    if nonempty_array(body.get("tools")) || present(body.get("tool_choice")) {
        features.insert(RequestFeature::Capability(LocalCapability::Tools));
    }
    if body
        .get("response_format")
        .and_then(Value::as_object)
        .and_then(|format| format.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "text")
    {
        features.insert(RequestFeature::Capability(
            LocalCapability::StructuredOutput,
        ));
    }
    if ["reasoning", "reasoning_effort", "include_reasoning"]
        .iter()
        .any(|field| present(body.get(*field)))
    {
        features.insert(RequestFeature::Capability(LocalCapability::Reasoning));
    }
    if nonempty_array(body.get("plugins")) {
        features.insert(RequestFeature::OpenRouterPlugins);
    }
    if body
        .get("modalities")
        .and_then(Value::as_array)
        .is_some_and(|modalities| {
            modalities
                .iter()
                .any(|modality| modality.as_str().is_some_and(|value| value != "text"))
        })
    {
        features.insert(RequestFeature::NonTextOutput);
    }

    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        infer_chat_message_features(messages, &mut features);
    }

    features
}

fn infer_chat_message_features(messages: &[Value], features: &mut BTreeSet<RequestFeature>) {
    for message in messages {
        let Some(message) = message.as_object() else {
            features.insert(RequestFeature::UnsupportedContent);
            continue;
        };
        let Some(role) = message
            .get("role")
            .and_then(Value::as_str)
            .filter(|role| !role.is_empty())
        else {
            features.insert(RequestFeature::UnsupportedContent);
            continue;
        };
        if !matches!(role, "developer" | "system" | "user" | "assistant" | "tool") {
            features.insert(RequestFeature::UnsupportedContent);
        }

        let has_tool_calls = match message.get("tool_calls") {
            None | Some(Value::Null) => false,
            Some(Value::Array(calls)) if !calls.is_empty() => {
                features.insert(RequestFeature::Capability(LocalCapability::Tools));
                if !calls.iter().all(|call| valid_tool_call_id(call).is_some()) {
                    features.insert(RequestFeature::UnsupportedContent);
                }
                true
            }
            Some(_) => {
                features.insert(RequestFeature::UnsupportedContent);
                true
            }
        };
        if present(message.get("function_call")) {
            features.insert(RequestFeature::Capability(LocalCapability::Tools));
            features.insert(RequestFeature::UnsupportedContent);
        }
        if role == "tool" {
            features.insert(RequestFeature::Capability(LocalCapability::Tools));
            if !message.get("tool_call_id").is_some_and(Value::is_string) {
                features.insert(RequestFeature::UnsupportedContent);
            }
        }

        match message.get("content") {
            Some(Value::String(_)) => {}
            Some(Value::Array(blocks)) if !blocks.is_empty() => {
                for block in blocks {
                    infer_chat_content_block_feature(block, role, features);
                }
            }
            None | Some(Value::Null) if role == "assistant" && has_tool_calls => {}
            _ => {
                features.insert(RequestFeature::UnsupportedContent);
            }
        }
    }
}

fn valid_tool_call_id(call: &Value) -> Option<&str> {
    let call = call.as_object()?;
    let id = call.get("id")?.as_str().filter(|id| !id.is_empty())?;
    if call.get("type")?.as_str()? != "function" {
        return None;
    }
    let function = call.get("function")?.as_object()?;
    function
        .get("name")?
        .as_str()
        .filter(|name| !name.is_empty())?;
    function.get("arguments")?.as_str()?;
    Some(id)
}

fn infer_chat_content_block_feature(
    block: &Value,
    role: &str,
    features: &mut BTreeSet<RequestFeature>,
) {
    let Some(block) = block.as_object() else {
        features.insert(RequestFeature::UnsupportedContent);
        return;
    };
    let valid_text = || block.get("text").is_some_and(Value::is_string);
    let valid_media = |field: &str, value_fields: &[&str]| {
        block
            .get(field)
            .and_then(Value::as_object)
            .is_some_and(|media| {
                value_fields.iter().any(|field| {
                    media
                        .get(*field)
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty())
                })
            })
    };
    let capability = match block.get("type").and_then(Value::as_str) {
        Some("text") if valid_text() => None,
        Some("image_url") if role == "user" && valid_media("image_url", &["url"]) => {
            Some(LocalCapability::ImageInput)
        }
        Some("input_audio") if role == "user" && valid_media("input_audio", &["data", "url"]) => {
            Some(LocalCapability::AudioInput)
        }
        Some("input_video") if role == "user" && valid_media("input_video", &["data", "url"]) => {
            Some(LocalCapability::VideoInput)
        }
        _ => {
            features.insert(RequestFeature::UnsupportedContent);
            return;
        }
    };
    if let Some(capability) = capability {
        features.insert(RequestFeature::Capability(capability));
    }
}

fn infer_anthropic_features(body: &Map<String, Value>) -> BTreeSet<RequestFeature> {
    let mut features = BTreeSet::from([RequestFeature::Capability(LocalCapability::Messages)]);

    if is_stream_true(body) {
        features.insert(RequestFeature::Capability(LocalCapability::Stream));
    }
    if nonempty_array(body.get("tools")) || present(body.get("tool_choice")) {
        features.insert(RequestFeature::Capability(LocalCapability::Tools));
    }
    if let Some(thinking) = body.get("thinking").filter(|value| !value.is_null()) {
        match thinking
            .as_object()
            .and_then(|obj| obj.get("type"))
            .and_then(Value::as_str)
        {
            Some("disabled") => {}
            Some("enabled" | "adaptive") => {
                features.insert(RequestFeature::Capability(LocalCapability::Reasoning));
            }
            _ => {
                features.insert(RequestFeature::UnsupportedContent);
            }
        }
    }
    if let Some(output_config) = body.get("output_config").filter(|value| !value.is_null()) {
        infer_anthropic_output_config(output_config, &mut features);
    }
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        infer_anthropic_message_features(messages, &mut features);
    }

    features
}

fn infer_anthropic_output_config(output_config: &Value, features: &mut BTreeSet<RequestFeature>) {
    let Some(cfg) = output_config.as_object() else {
        features.insert(RequestFeature::UnsupportedContent);
        return;
    };
    match cfg.get("format") {
        None | Some(Value::Null) => {}
        Some(Value::Object(fmt)) => match fmt.get("type").and_then(Value::as_str) {
            Some("json_schema") => {
                features.insert(RequestFeature::Capability(
                    LocalCapability::StructuredOutput,
                ));
            }
            Some("text") => {}
            _ => {
                features.insert(RequestFeature::UnsupportedContent);
            }
        },
        Some(_) => {
            features.insert(RequestFeature::UnsupportedContent);
        }
    }
}

fn infer_anthropic_message_features(messages: &[Value], features: &mut BTreeSet<RequestFeature>) {
    for message in messages {
        let Some(message) = message.as_object() else {
            features.insert(RequestFeature::UnsupportedContent);
            continue;
        };
        let valid_role = message
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| matches!(role, "user" | "assistant"));
        if !valid_role {
            features.insert(RequestFeature::UnsupportedContent);
        }
        match message.get("content") {
            Some(Value::String(_)) => {}
            Some(Value::Array(blocks)) if !blocks.is_empty() => {
                for block in blocks {
                    infer_anthropic_block_feature(block, features);
                }
            }
            _ => {
                features.insert(RequestFeature::UnsupportedContent);
            }
        }
    }
}

fn infer_anthropic_block_feature(block: &Value, features: &mut BTreeSet<RequestFeature>) {
    let Some(block) = block.as_object() else {
        features.insert(RequestFeature::UnsupportedContent);
        return;
    };
    let capability = match block.get("type").and_then(Value::as_str) {
        Some("text") if block.get("text").is_some_and(Value::is_string) => None,
        Some("thinking" | "redacted_thinking") => Some(LocalCapability::Reasoning),
        Some("tool_use" | "tool_result") => Some(LocalCapability::Tools),
        Some("image") => Some(LocalCapability::ImageInput),
        _ => {
            features.insert(RequestFeature::UnsupportedContent);
            return;
        }
    };
    if let Some(capability) = capability {
        features.insert(RequestFeature::Capability(capability));
    }
}

fn is_stream_true(body: &Map<String, Value>) -> bool {
    body.get("stream").and_then(Value::as_bool).unwrap_or(false)
}

fn present(value: Option<&Value>) -> bool {
    value.is_some_and(|value| !value.is_null())
}

fn nonempty_array(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|values| !values.is_empty())
}
