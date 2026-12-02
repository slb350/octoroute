use super::*;
use serde_json::json;

fn anthropic_request(value: Value) -> GatewayRequest {
    GatewayRequest::parse_for_protocol(
        &serde_json::to_vec(&value).expect("serialize anthropic request"),
        InboundProtocol::AnthropicMessages,
    )
    .expect("valid anthropic envelope")
}

#[test]
fn anthropic_minimal_request_requires_only_messages_capability() {
    let request = anthropic_request(json!({
        "model": "worker",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": [{"type": "text", "text": "world"}]}
        ]
    }));

    assert_eq!(
        request.features(),
        &BTreeSet::from([RequestFeature::Capability(LocalCapability::Messages)])
    );
    assert_eq!(request.output_token_budget(4096).expect("budget"), 1024);

    let omitted_budget = anthropic_request(json!({
        "model": "worker",
        "messages": [{"role": "user", "content": "hello"}]
    }));
    assert_eq!(
        omitted_budget.output_token_budget(4096).expect("default"),
        4096
    );
}

#[test]
fn anthropic_infers_stream_tools_thinking_structured_output_and_block_capabilities() {
    let request = anthropic_request(json!({
        "model": "worker",
        "stream": true,
        "tools": [{"name": "lookup", "input_schema": {"type": "object"}}],
        "thinking": {"type": "enabled", "budget_tokens": 2048},
        "output_config": {"format": {"type": "json_schema", "schema": {"type": "object"}}},
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": "describe"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}},
                    {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}
                ]
            },
            {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "hmm"},
                    {"type": "redacted_thinking", "data": "enc"},
                    {"type": "tool_use", "id": "t2", "name": "lookup", "input": {}}
                ]
            }
        ]
    }));

    assert_eq!(
        request.features(),
        &BTreeSet::from([
            RequestFeature::Capability(LocalCapability::Messages),
            RequestFeature::Capability(LocalCapability::Stream),
            RequestFeature::Capability(LocalCapability::Tools),
            RequestFeature::Capability(LocalCapability::StructuredOutput),
            RequestFeature::Capability(LocalCapability::ImageInput),
            RequestFeature::Capability(LocalCapability::Reasoning),
        ])
    );

    let adaptive = anthropic_request(json!({
        "model": "worker",
        "thinking": {"type": "adaptive"},
        "tool_choice": {"type": "auto"},
        "messages": [{"role": "user", "content": "hi"}]
    }));
    assert!(
        adaptive
            .features()
            .contains(&RequestFeature::Capability(LocalCapability::Reasoning))
    );
    assert!(
        adaptive
            .features()
            .contains(&RequestFeature::Capability(LocalCapability::Tools))
    );
    assert!(
        !adaptive
            .features()
            .contains(&RequestFeature::UnsupportedContent)
    );
}

#[test]
fn anthropic_disabled_thinking_and_text_output_config_require_no_extra_capabilities() {
    for output_config in [
        json!(null),
        json!({}),
        json!({"format": null}),
        json!({"format": {"type": "text"}}),
    ] {
        let request = anthropic_request(json!({
            "model": "worker",
            "thinking": {"type": "disabled"},
            "tools": [],
            "tool_choice": null,
            "output_config": output_config,
            "messages": [{"role": "user", "content": "hello"}]
        }));
        assert_eq!(
            request.features(),
            &BTreeSet::from([RequestFeature::Capability(LocalCapability::Messages)]),
            "unexpected features for output_config={output_config}"
        );
    }
}

#[test]
fn anthropic_block_types_individually_map_without_unsupported_content() {
    for (block, expected) in [
        (
            json!({"type": "thinking", "thinking": "step"}),
            LocalCapability::Reasoning,
        ),
        (
            json!({"type": "redacted_thinking", "data": "opaque"}),
            LocalCapability::Reasoning,
        ),
        (
            json!({"type": "tool_use", "id": "t1", "name": "fn", "input": {}}),
            LocalCapability::Tools,
        ),
        (
            json!({"type": "tool_result", "tool_use_id": "t1", "content": "done"}),
            LocalCapability::Tools,
        ),
        (
            json!({"type": "image", "source": {"type": "url", "url": "https://example.test/a.png"}}),
            LocalCapability::ImageInput,
        ),
    ] {
        let request = anthropic_request(json!({
            "model": "worker",
            "messages": [{"role": "user", "content": [block]}]
        }));
        assert_eq!(
            request.features(),
            &BTreeSet::from([
                RequestFeature::Capability(LocalCapability::Messages),
                RequestFeature::Capability(expected),
            ])
        );
    }
}

#[test]
fn anthropic_malformed_thinking_output_config_messages_and_blocks_fail_closed() {
    let invalid_bodies = [
        json!({"model": "worker", "thinking": "enabled", "messages": [{"role": "user", "content": "hi"}]}),
        json!({"model": "worker", "thinking": {}, "messages": [{"role": "user", "content": "hi"}]}),
        json!({"model": "worker", "thinking": {"type": "other"}, "messages": [{"role": "user", "content": "hi"}]}),
        json!({"model": "worker", "output_config": "json", "messages": [{"role": "user", "content": "hi"}]}),
        json!({"model": "worker", "output_config": {"format": "json_schema"}, "messages": [{"role": "user", "content": "hi"}]}),
        json!({"model": "worker", "output_config": {"format": {}}, "messages": [{"role": "user", "content": "hi"}]}),
        json!({"model": "worker", "output_config": {"format": {"type": "xml"}}, "messages": [{"role": "user", "content": "hi"}]}),
        json!({"model": "worker", "messages": ["not-an-object"]}),
        json!({"model": "worker", "messages": [{"role": "system", "content": "hi"}]}),
        json!({"model": "worker", "messages": [{"role": "tool", "content": "hi"}]}),
        json!({"model": "worker", "messages": [{"content": "hi"}]}),
        json!({"model": "worker", "messages": [{"role": "user"}]}),
        json!({"model": "worker", "messages": [{"role": "user", "content": null}]}),
        json!({"model": "worker", "messages": [{"role": "user", "content": []}]}),
        json!({"model": "worker", "messages": [{"role": "user", "content": ["not-an-object"]}]}),
        json!({"model": "worker", "messages": [{"role": "user", "content": [{"type": "text", "text": 42}]}]}),
        json!({"model": "worker", "messages": [{"role": "user", "content": [{"type": "document"}]}]}),
        json!({"model": "worker", "messages": [{"role": "user", "content": [{"text": "missing-type"}]}]}),
    ];

    for body in invalid_bodies {
        let request = anthropic_request(body.clone());
        assert!(
            request
                .features()
                .contains(&RequestFeature::UnsupportedContent),
            "expected UnsupportedContent for {body}"
        );
    }
}
