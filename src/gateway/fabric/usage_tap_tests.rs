//! Unit tests for zero-DOM passive token usage extraction across OpenAI, Anthropic, and Responses.

use super::usage_tap::{
    ExtractedUsage, contains_usage_candidate, extract_usage_from_json, extract_usage_from_slice,
};
use serde_json::json;

#[test]
fn extracts_openai_anthropic_and_responses_usage_shapes() {
    let openai = json!({
        "usage": {
            "prompt_tokens": 1200,
            "completion_tokens": 350,
            "prompt_tokens_details": {"cached_tokens": 800}
        }
    });
    assert_eq!(
        extract_usage_from_json(&openai),
        Some(ExtractedUsage {
            input_tokens: 1200,
            output_tokens: 350,
            cache_read_tokens: 800,
            cache_write_tokens: 0,
        })
    );

    // OpenAI `include_usage: true` intermediate deltas emit `"usage": null`.
    assert_eq!(
        extract_usage_from_slice(br#"{"choices":[{"delta":{"content":"hi"}}],"usage":null}"#),
        None
    );

    let anthropic_start = json!({
        "type": "message_start",
        "message": {
            "usage": {
                "input_tokens": 500,
                "cache_read_input_tokens": 300,
                "cache_creation_input_tokens": 100
            }
        }
    });
    let anthropic_delta = json!({
        "type": "message_delta",
        "usage": { "output_tokens": 90 }
    });
    let mut combined = ExtractedUsage::default();
    combined.merge(extract_usage_from_json(&anthropic_start).expect("start"));
    combined.merge(extract_usage_from_json(&anthropic_delta).expect("delta"));
    assert_eq!(
        combined,
        ExtractedUsage {
            input_tokens: 500,
            output_tokens: 90,
            cache_read_tokens: 300,
            cache_write_tokens: 100,
        }
    );

    let responses = json!({
        "type": "response.completed",
        "response": {
            "usage": {
                "input_tokens": 700,
                "output_tokens": 150,
                "input_tokens_details": {"cached_tokens": 400}
            }
        }
    });
    assert_eq!(
        extract_usage_from_json(&responses),
        Some(ExtractedUsage {
            input_tokens: 700,
            output_tokens: 150,
            cache_read_tokens: 400,
            cache_write_tokens: 0,
        })
    );
}

#[test]
fn escaped_usage_key_passes_prefilter_and_parses() {
    let escaped = br#"{"\u0075sage":{"prompt_tokens":42,"completion_tokens":7}}"#;
    assert!(contains_usage_candidate(escaped));
    assert_eq!(
        extract_usage_from_slice(escaped),
        Some(ExtractedUsage {
            input_tokens: 42,
            output_tokens: 7,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })
    );
}

#[test]
fn extracted_usage_nonzero_merge_prefilter_json_capture_and_visitors_cover_boundaries() {
    use super::usage_tap::{
        JsonCapture, MAX_JSON_INSPECT_BYTES, MaybeCachedTokens, MaybeNestedUsage, MaybeU64,
        MaybeUsage, UsageEnvelope, is_event_stream_content_type, trim_ascii,
    };
    use axum::body::Bytes;
    use serde::Deserialize;

    // All-zero usage returns None; each single non-zero field alone returns Some.
    assert_eq!(
        extract_usage_from_slice(br#"{"usage":{"prompt_tokens":0,"completion_tokens":0}}"#),
        None
    );
    for (raw, expected) in [
        (
            br#"{"usage":{"prompt_tokens":1}}"#.as_slice(),
            ExtractedUsage {
                input_tokens: 1,
                ..Default::default()
            },
        ),
        (
            br#"{"usage":{"completion_tokens":2}}"#.as_slice(),
            ExtractedUsage {
                output_tokens: 2,
                ..Default::default()
            },
        ),
        (
            br#"{"usage":{"cache_read_input_tokens":3}}"#.as_slice(),
            ExtractedUsage {
                cache_read_tokens: 3,
                ..Default::default()
            },
        ),
        (
            br#"{"usage":{"cache_creation_input_tokens":4}}"#.as_slice(),
            ExtractedUsage {
                cache_write_tokens: 4,
                ..Default::default()
            },
        ),
    ] {
        assert_eq!(extract_usage_from_slice(raw), Some(expected));
    }

    // Merging a zero output_tokens update must not clobber previously recorded output_tokens.
    let mut acc = ExtractedUsage {
        input_tokens: 10,
        output_tokens: 90,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    };
    acc.merge(ExtractedUsage {
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 5,
        cache_write_tokens: 0,
    });
    assert_eq!(acc.output_tokens, 90);
    assert_eq!(acc.cache_read_tokens, 5);

    // Helpers: trim_ascii, content-type check, prefilter negative case.
    assert_eq!(trim_ascii(b" \t hi \r\n"), b"hi");
    assert!(is_event_stream_content_type(
        "text/event-stream; charset=utf-8"
    ));
    assert!(!is_event_stream_content_type("application/json"));
    assert!(!contains_usage_candidate(b"{\"choices\":[]}"));
    assert!(contains_usage_candidate(b"{\"usage\":{}}"));

    // JsonCapture single/buffered/empty/overflow transitions.
    let mut cap = JsonCapture::Empty;
    assert_eq!(cap.as_slice(), None);
    cap.push(&Bytes::new());
    assert_eq!(cap.as_slice(), None);
    cap.push(&Bytes::new());
    assert_eq!(cap.as_slice(), None);

    let mut multi = JsonCapture::Empty;
    multi.push(&Bytes::from_static(b"abc"));
    assert_eq!(multi.as_slice(), Some(b"abc".as_slice()));
    multi.push(&Bytes::from_static(b"def"));
    assert_eq!(multi.as_slice(), Some(b"abcdef".as_slice()));
    multi.push(&Bytes::from_static(b"ghi"));
    assert_eq!(multi.as_slice(), Some(b"abcdefghi".as_slice()));
    multi.push(&Bytes::from(vec![b'x'; MAX_JSON_INSPECT_BYTES]));
    assert_eq!(multi.as_slice(), None);

    let mut single_overflow = JsonCapture::Empty;
    single_overflow.push(&Bytes::from(vec![b'a'; MAX_JSON_INSPECT_BYTES / 2 + 10]));
    single_overflow.push(&Bytes::from(vec![b'b'; MAX_JSON_INSPECT_BYTES / 2 + 10]));
    assert_eq!(single_overflow.as_slice(), None);

    // Every serde Visitor::expecting string is exercised via BytesDeserializer.
    let err_env = UsageEnvelope::deserialize(serde::de::value::BytesDeserializer::<
        serde::de::value::Error,
    >::new(&[]))
    .err()
    .expect("bytes rejected")
    .to_string();
    assert!(err_env.contains("a JSON object"), "{err_env}");
    let err_nested = MaybeNestedUsage::deserialize(serde::de::value::BytesDeserializer::<
        serde::de::value::Error,
    >::new(&[]))
    .err()
    .expect("bytes rejected")
    .to_string();
    assert!(err_nested.contains("any JSON value"), "{err_nested}");
    let err_usage = MaybeUsage::deserialize(serde::de::value::BytesDeserializer::<
        serde::de::value::Error,
    >::new(&[]))
    .err()
    .expect("bytes rejected")
    .to_string();
    assert!(err_usage.contains("usage object or null"), "{err_usage}");
    let err_cached = MaybeCachedTokens::deserialize(serde::de::value::BytesDeserializer::<
        serde::de::value::Error,
    >::new(&[]))
    .err()
    .expect("bytes rejected")
    .to_string();
    assert!(
        err_cached.contains("token details object or null"),
        "{err_cached}"
    );
    let err_u64 = MaybeU64::deserialize(serde::de::value::BytesDeserializer::<
        serde::de::value::Error,
    >::new(&[]))
    .err()
    .expect("bytes rejected")
    .to_string();
    assert!(
        err_u64.contains("optional non-negative integer"),
        "{err_u64}"
    );
}

#[tokio::test]
async fn usage_tapped_stream_extracts_split_sse_lines_overflows_multichunk_json_and_early_drop() {
    use super::{
        metrics::FabricMetrics,
        state::{StateStore, UsageFilter},
        test_support::example_config,
        usage_tap::{MAX_SSE_LINE_BYTES, UsageTapContext, attach_usage_tap},
    };
    use axum::{
        body::{Body, Bytes, to_bytes},
        http::{Response, header::CONTENT_TYPE},
    };
    use futures_util::StreamExt;
    use std::{sync::Arc, time::Instant};

    let config = example_config();
    let metrics = Arc::new(FabricMetrics::new(&config));
    let store = StateStore::in_memory().expect("memory store");

    let mk_ctx = |job: &str| UsageTapContext {
        client_name: "default".to_string(),
        route: "auto-route".to_string(),
        lease_id: None,
        job_id: Some(job.to_string()),
        target_kind: "provider".to_string(),
        target_name: "zai".to_string(),
        member_name: None,
        model: "glm-5.3".to_string(),
        protocol: "chat_completions".to_string(),
        status_code: 200,
        started_at: Instant::now(),
    };

    // 1. Split SSE lines, non-usage deltas, oversized lines (both buffered overflow & remaining overflow),
    // and trailing non-newline-terminated usage chunk at EOF.
    let huge_prefix = vec![b'x'; MAX_SSE_LINE_BYTES - 5];
    let sse_chunks: Vec<Result<Bytes, std::io::Error>> = vec![
        Ok(Bytes::from_static(
            b"data: {\"choices\":[]}\ndata: \ndata: [DONE]\ndata: {\"us",
        )),
        Ok(Bytes::from_static(b"age\":{\"prompt_tokens\":10}}\n")),
        // Partial line under limit followed by a newline chunk pushing combined length over MAX_SSE_LINE_BYTES.
        Ok(Bytes::from(huge_prefix)),
        Ok(Bytes::from_static(
            b"data: {\"usage\":{\"prompt_tokens\":999}}\n",
        )),
        // Oversized non-newline chunk sets overflow; following non-newline chunk must stay suppressed until '\n'.
        Ok(Bytes::from(vec![b'y'; MAX_SSE_LINE_BYTES + 10])),
        Ok(Bytes::from_static(
            b"data: {\"usage\":{\"prompt_tokens\":888}}",
        )),
        Ok(Bytes::from_static(
            b"\ndata: {\"usage\":{\"completion_tokens\":7}}",
        )),
    ];
    let body = Body::from_stream(futures_util::stream::iter(sse_chunks));
    let response = Response::builder()
        .status(200)
        .header(CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .body(body)
        .expect("sse response");
    let tapped = attach_usage_tap(
        response,
        mk_ctx("sse-job"),
        store.clone(),
        Arc::clone(&metrics),
    );
    let _ = to_bytes(tapped.into_body(), 4 * 1024 * 1024)
        .await
        .expect("drain sse");

    let sse_summary = store
        .query_usage(&UsageFilter {
            job_id: Some("sse-job".to_string()),
            ..Default::default()
        })
        .expect("sse usage");
    assert_eq!(sse_summary.totals.input_tokens, 10);
    assert_eq!(sse_summary.totals.output_tokens, 7);

    // 2. Multi-chunk non-SSE JSON response.
    let json_chunks: Vec<Result<Bytes, std::io::Error>> = vec![
        Ok(Bytes::from_static(b"{\"usage\":{")),
        Ok(Bytes::from_static(b"\"prompt_tokens\":21,")),
        Ok(Bytes::from_static(b"\"completion_tokens\":9}}")),
    ];
    let response = Response::builder()
        .status(200)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from_stream(futures_util::stream::iter(json_chunks)))
        .expect("json response");
    let tapped = attach_usage_tap(
        response,
        mk_ctx("json-job"),
        store.clone(),
        Arc::clone(&metrics),
    );
    let _ = to_bytes(tapped.into_body(), 1024 * 1024)
        .await
        .expect("drain json");
    let json_summary = store
        .query_usage(&UsageFilter {
            job_id: Some("json-job".to_string()),
            ..Default::default()
        })
        .expect("json usage");
    assert_eq!(json_summary.totals.input_tokens, 21);
    assert_eq!(json_summary.totals.output_tokens, 9);

    // 3. Dropping an SSE stream early (after chunk 1, before EOF) still flushes usage via Drop.
    let drop_chunks: Vec<Result<Bytes, std::io::Error>> = vec![
        Ok(Bytes::from_static(
            b"data: {\"usage\":{\"prompt_tokens\":33}}\n",
        )),
        Ok(Bytes::from_static(b"data: [DONE]\n")),
    ];
    let response = Response::builder()
        .status(200)
        .header(CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(futures_util::stream::iter(drop_chunks)))
        .expect("drop sse response");
    let tapped = attach_usage_tap(
        response,
        mk_ctx("drop-job"),
        store.clone(),
        Arc::clone(&metrics),
    );
    let mut stream = tapped.into_body().into_data_stream();
    let _ = stream.next().await;
    drop(stream);
    let drop_summary = store
        .query_usage(&UsageFilter {
            job_id: Some("drop-job".to_string()),
            ..Default::default()
        })
        .expect("drop usage");
    assert_eq!(drop_summary.totals.input_tokens, 33);
}
