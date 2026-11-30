//! Zero-prompt-logging stream tap that extracts token usage into SQLite and Prometheus.

use super::{
    metrics::FabricMetrics,
    state::{NewUsageEvent, StateStore},
    time_util::now_epoch_secs,
};
use axum::{
    body::{Body, BodyDataStream, Bytes},
    http::{Response, header::CONTENT_TYPE},
};
use futures_core::Stream;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};
use std::{
    borrow::Cow,
    fmt,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Instant,
};

pub(super) const MAX_JSON_INSPECT_BYTES: usize = 2_097_152; // 2 MiB cap on non-SSE inspection buffer
pub(super) const MAX_SSE_LINE_BYTES: usize = 131_072; // 128 KiB cap per SSE line

/// Metadata attached to one committed response for passive usage attribution.
#[derive(Debug, Clone)]
pub(crate) struct UsageTapContext {
    pub(crate) client_name: String,
    pub(crate) route: String,
    pub(crate) lease_id: Option<String>,
    pub(crate) job_id: Option<String>,
    pub(crate) target_kind: String,
    pub(crate) target_name: String,
    pub(crate) member_name: Option<String>,
    pub(crate) model: String,
    pub(crate) protocol: String,
    pub(crate) status_code: u16,
    pub(crate) started_at: Instant,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExtractedUsage {
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_write_tokens: u64,
}

impl ExtractedUsage {
    fn is_nonzero(self) -> bool {
        self.input_tokens > 0
            || self.output_tokens > 0
            || self.cache_read_tokens > 0
            || self.cache_write_tokens > 0
    }

    pub(super) fn merge(&mut self, other: Self) {
        if other.input_tokens > 0 {
            self.input_tokens = other.input_tokens;
        }
        if other.output_tokens > 0 {
            self.output_tokens = other.output_tokens;
        }
        if other.cache_read_tokens > 0 {
            self.cache_read_tokens = other.cache_read_tokens;
        }
        if other.cache_write_tokens > 0 {
            self.cache_write_tokens = other.cache_write_tokens;
        }
    }
}

/// Non-SSE body capture keeping single-chunk responses zero-copy.
pub(super) enum JsonCapture {
    Empty,
    Single(Bytes),
    Buffered(Vec<u8>),
    Overflow,
}

impl JsonCapture {
    pub(super) fn push(&mut self, chunk: &Bytes) {
        match self {
            Self::Overflow => {}
            Self::Empty => {
                if chunk.len() <= MAX_JSON_INSPECT_BYTES {
                    *self = Self::Single(chunk.clone());
                } else {
                    *self = Self::Overflow;
                }
            }
            Self::Single(first) => {
                let total = first.len().saturating_add(chunk.len());
                if total <= MAX_JSON_INSPECT_BYTES {
                    let mut buf = Vec::with_capacity(total);
                    buf.extend_from_slice(first);
                    buf.extend_from_slice(chunk);
                    *self = Self::Buffered(buf);
                } else {
                    *self = Self::Overflow;
                }
            }
            Self::Buffered(buf) => {
                if buf.len().saturating_add(chunk.len()) <= MAX_JSON_INSPECT_BYTES {
                    buf.extend_from_slice(chunk);
                } else {
                    *self = Self::Overflow;
                }
            }
        }
    }

    pub(super) fn as_slice(&self) -> Option<&[u8]> {
        match self {
            Self::Single(bytes) if !bytes.is_empty() => Some(bytes),
            Self::Buffered(buf) if !buf.is_empty() => Some(buf),
            _ => None,
        }
    }
}

/// Wrap `response` to forward bytes unchanged while recording token usage on completion.
pub(crate) fn attach_usage_tap(
    response: Response<Body>,
    context: UsageTapContext,
    store: StateStore,
    metrics: Arc<FabricMetrics>,
) -> Response<Body> {
    let is_sse = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_event_stream_content_type);
    let (parts, body) = response.into_parts();
    let stream = UsageTappedStream {
        inner: body.into_data_stream(),
        is_sse,
        sse_line_buf: Vec::new(),
        sse_line_overflow: false,
        json_capture: JsonCapture::Empty,
        usage: ExtractedUsage::default(),
        context: Some(context),
        store,
        metrics,
    };
    Response::from_parts(parts, Body::from_stream(stream))
}

pub(super) fn is_event_stream_content_type(ct: &str) -> bool {
    let media = ct.split(';').next().unwrap_or(ct).trim();
    media.eq_ignore_ascii_case("text/event-stream")
}

struct UsageTappedStream {
    inner: BodyDataStream,
    is_sse: bool,
    sse_line_buf: Vec<u8>,
    sse_line_overflow: bool,
    json_capture: JsonCapture,
    usage: ExtractedUsage,
    context: Option<UsageTapContext>,
    store: StateStore,
    metrics: Arc<FabricMetrics>,
}

impl UsageTappedStream {
    fn observe_chunk(&mut self, chunk: &Bytes) {
        if self.is_sse {
            let mut remaining: &[u8] = chunk;
            while let Some(pos) = remaining.iter().position(|&b| b == b'\n') {
                let line = &remaining[..pos];
                remaining = &remaining[pos + 1..];
                if self.sse_line_overflow {
                    self.sse_line_overflow = false;
                } else if self.sse_line_buf.is_empty() {
                    self.process_sse_line_bytes(line);
                } else if self.sse_line_buf.len().saturating_add(line.len()) <= MAX_SSE_LINE_BYTES {
                    self.sse_line_buf.extend_from_slice(line);
                    let buffered = std::mem::take(&mut self.sse_line_buf);
                    self.process_sse_line_bytes(&buffered);
                    self.sse_line_buf = buffered;
                    self.sse_line_buf.clear();
                } else {
                    self.sse_line_buf = Vec::new();
                }
            }
            if !self.sse_line_overflow {
                if self.sse_line_buf.len().saturating_add(remaining.len()) <= MAX_SSE_LINE_BYTES {
                    self.sse_line_buf.extend_from_slice(remaining);
                } else {
                    self.sse_line_overflow = true;
                    self.sse_line_buf = Vec::new();
                }
            }
        } else {
            self.json_capture.push(chunk);
        }
    }

    fn process_sse_line_bytes(&mut self, line: &[u8]) {
        let trimmed = trim_ascii(line);
        let Some(data) = trimmed.strip_prefix(b"data:") else {
            return;
        };
        let payload = trim_ascii(data);
        // Fast path: skip JSON parsing on empty payloads, `[DONE]`, and >99% of SSE deltas
        // carrying no `"usage"` key (while preserving escaped `\u....` keys for RFC 8259 correctness).
        if !contains_usage_candidate(payload) {
            return;
        }
        if let Some(extracted) = extract_usage_from_slice(payload) {
            self.usage.merge(extracted);
        }
    }

    fn finish(&mut self) {
        let Some(ctx) = self.context.take() else {
            return;
        };
        if self.is_sse {
            let tail = std::mem::take(&mut self.sse_line_buf);
            self.process_sse_line_bytes(&tail);
        } else {
            let capture = std::mem::replace(&mut self.json_capture, JsonCapture::Empty);
            if let Some(bytes) = capture.as_slice()
                && contains_usage_candidate(bytes)
                && let Some(extracted) = extract_usage_from_slice(bytes)
            {
                self.usage.merge(extracted);
            }
        }

        let target_key = format!("{}:{}", ctx.target_kind, ctx.target_name);
        self.metrics.record_tokens(
            &target_key,
            self.usage.input_tokens,
            self.usage.output_tokens,
            self.usage.cache_read_tokens,
            self.usage.cache_write_tokens,
        );

        let duration_ms = u64::try_from(ctx.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.store.enqueue_usage(NewUsageEvent {
            ts: now_epoch_secs(),
            client_name: ctx.client_name,
            route: ctx.route,
            lease_id: ctx.lease_id,
            job_id: ctx.job_id,
            target_kind: ctx.target_kind,
            target_name: ctx.target_name,
            member_name: ctx.member_name,
            model: ctx.model,
            protocol: ctx.protocol,
            status_code: ctx.status_code,
            input_tokens: self.usage.input_tokens,
            output_tokens: self.usage.output_tokens,
            cache_read_tokens: self.usage.cache_read_tokens,
            cache_write_tokens: self.usage.cache_write_tokens,
            duration_ms,
        });
    }
}

impl Stream for UsageTappedStream {
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(context) {
            Poll::Ready(Some(Ok(chunk))) => {
                self.observe_chunk(&chunk);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => {
                self.finish();
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                self.finish();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for UsageTappedStream {
    fn drop(&mut self) {
        self.finish();
    }
}

pub(super) fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

pub(super) fn contains_usage_candidate(bytes: &[u8]) -> bool {
    contains_subslice(bytes, b"\"usage\"") || contains_subslice(bytes, b"\\u")
}

/// Zero-DOM streaming deserializer extracting `usage`, `message.usage`, or `response.usage`.
pub(crate) fn extract_usage_from_slice(bytes: &[u8]) -> Option<ExtractedUsage> {
    let envelope: UsageEnvelope = serde_json::from_slice(bytes).ok()?;
    envelope
        .usage
        .or(envelope.message_usage)
        .or(envelope.response_usage)
        .filter(|u| u.is_nonzero())
}

#[derive(Default)]
pub(super) struct UsageEnvelope {
    usage: Option<ExtractedUsage>,
    message_usage: Option<ExtractedUsage>,
    response_usage: Option<ExtractedUsage>,
}

impl<'de> de::Deserialize<'de> for UsageEnvelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvVisitor;
        impl<'de> Visitor<'de> for EnvVisitor {
            type Value = UsageEnvelope;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = UsageEnvelope::default();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "usage" => out.usage = map.next_value::<MaybeUsage>()?.0,
                        "message" => out.message_usage = map.next_value::<MaybeNestedUsage>()?.0,
                        "response" => out.response_usage = map.next_value::<MaybeNestedUsage>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_map(EnvVisitor)
    }
}

macro_rules! ignore_non_map_values {
    ($value:expr) => {
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok($value)
        }
    };
}

pub(super) struct MaybeNestedUsage(Option<ExtractedUsage>);

impl<'de> de::Deserialize<'de> for MaybeNestedUsage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NestedVisitor;
        impl<'de> Visitor<'de> for NestedVisitor {
            type Value = MaybeNestedUsage;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut found = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if key.as_ref() == "usage" {
                        found = map.next_value::<MaybeUsage>()?.0;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(MaybeNestedUsage(found))
            }
            ignore_non_map_values!(MaybeNestedUsage(None));
        }
        deserializer.deserialize_any(NestedVisitor)
    }
}

pub(super) struct MaybeUsage(Option<ExtractedUsage>);

impl<'de> de::Deserialize<'de> for MaybeUsage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UsageVisitor;
        impl<'de> Visitor<'de> for UsageVisitor {
            type Value = MaybeUsage;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("usage object or null")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut prompt_tokens = None;
                let mut input_tokens = None;
                let mut completion_tokens = None;
                let mut output_tokens = None;
                let mut cache_read_direct = None;
                let mut prompt_cached = None;
                let mut input_cached = None;
                let mut cache_write = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "prompt_tokens" => prompt_tokens = map.next_value::<MaybeU64>()?.0,
                        "input_tokens" => input_tokens = map.next_value::<MaybeU64>()?.0,
                        "completion_tokens" => completion_tokens = map.next_value::<MaybeU64>()?.0,
                        "output_tokens" => output_tokens = map.next_value::<MaybeU64>()?.0,
                        "cache_read_input_tokens" => {
                            cache_read_direct = map.next_value::<MaybeU64>()?.0;
                        }
                        "prompt_tokens_details" => {
                            prompt_cached = map.next_value::<MaybeCachedTokens>()?.0;
                        }
                        "input_tokens_details" => {
                            input_cached = map.next_value::<MaybeCachedTokens>()?.0;
                        }
                        "cache_creation_input_tokens" => {
                            cache_write = map.next_value::<MaybeU64>()?.0;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                let usage = ExtractedUsage {
                    input_tokens: prompt_tokens.or(input_tokens).unwrap_or(0),
                    output_tokens: completion_tokens.or(output_tokens).unwrap_or(0),
                    cache_read_tokens: cache_read_direct
                        .or(prompt_cached)
                        .or(input_cached)
                        .unwrap_or(0),
                    cache_write_tokens: cache_write.unwrap_or(0),
                };
                Ok(MaybeUsage(usage.is_nonzero().then_some(usage)))
            }
            ignore_non_map_values!(MaybeUsage(None));
        }
        deserializer.deserialize_any(UsageVisitor)
    }
}

pub(super) struct MaybeCachedTokens(Option<u64>);

impl<'de> de::Deserialize<'de> for MaybeCachedTokens {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DetailsVisitor;
        impl<'de> Visitor<'de> for DetailsVisitor {
            type Value = MaybeCachedTokens;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("token details object or null")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut cached = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if key.as_ref() == "cached_tokens" {
                        cached = map.next_value::<MaybeU64>()?.0;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(MaybeCachedTokens(cached))
            }
            ignore_non_map_values!(MaybeCachedTokens(None));
        }
        deserializer.deserialize_any(DetailsVisitor)
    }
}

pub(super) struct MaybeU64(Option<u64>);

impl<'de> de::Deserialize<'de> for MaybeU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct U64Visitor;
        impl<'de> Visitor<'de> for U64Visitor {
            type Value = MaybeU64;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("optional non-negative integer")
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(MaybeU64(Some(v)))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(MaybeU64(u64::try_from(v).ok()))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(MaybeU64(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MaybeU64(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MaybeU64(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(MaybeU64(None))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeU64(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MaybeU64(None))
            }
        }
        deserializer.deserialize_any(U64Visitor)
    }
}

/// Extract normalized token counts from a parsed JSON value (used in unit tests).
#[cfg(test)]
pub(crate) fn extract_usage_from_json(value: &serde_json::Value) -> Option<ExtractedUsage> {
    let bytes = serde_json::to_vec(value).ok()?;
    extract_usage_from_slice(&bytes)
}
