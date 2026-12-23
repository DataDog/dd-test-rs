// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use serde::Serialize;
use std::collections::BTreeMap;

/// The `citestcycle` intake caps every string value in `content.meta` and payload
/// `metadata` at 5,000 UTF-16 code units.
pub const MAX_META_VALUE_UTF16: usize = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Test,
    Suite,
    Module,
    Session,
}

impl Kind {
    pub fn event_type(self) -> &'static str {
        match self {
            Kind::Test => "test",
            Kind::Suite => "test_suite_end",
            Kind::Module => "test_module_end",
            Kind::Session => "test_session_end",
        }
    }

    fn version(self) -> u32 {
        match self {
            Kind::Test => 2,
            _ => 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Span {
    pub kind: Kind,
    pub trace_id: u64,
    pub span_id: u64,
    pub session_id: u64,
    pub module_id: u64,
    pub suite_id: u64,
    pub name: String,
    pub resource: String,
    pub service: String,
    pub start: i64,
    pub duration: i64,
    pub error: bool,
    pub meta: BTreeMap<String, String>,
    pub metrics: BTreeMap<String, f64>,
}

impl Span {
    pub fn new(kind: Kind, name: &str, resource: &str, service: &str, start: i64) -> Span {
        Span {
            kind,
            trace_id: 0,
            span_id: 0,
            session_id: 0,
            module_id: 0,
            suite_id: 0,
            name: name.to_string(),
            resource: resource.to_string(),
            service: service.to_string(),
            start,
            duration: 0,
            error: false,
            meta: BTreeMap::new(),
            metrics: BTreeMap::new(),
        }
    }

    pub fn set(&mut self, key: &str, value: impl Into<String>) {
        self.meta.insert(key.to_string(), value.into());
    }

    pub fn set_metric(&mut self, key: &str, value: f64) {
        self.metrics.insert(key.to_string(), value);
    }

    fn event(&self) -> Event<'_> {
        let test = self.kind == Kind::Test;
        Event {
            kind: self.kind.event_type(),
            version: self.kind.version(),
            content: Content {
                trace_id: test.then_some(self.trace_id),
                span_id: test.then_some(self.span_id),
                parent_id: test.then_some(0),
                test_session_id: self.session_id,
                test_module_id: (self.kind != Kind::Session).then_some(self.module_id),
                test_suite_id: matches!(self.kind, Kind::Test | Kind::Suite).then_some(self.suite_id),
                kind: self.kind.event_type(),
                name: &self.name,
                resource: &self.resource,
                service: &self.service,
                start: self.start,
                duration: self.duration,
                error: self.error as u8,
                meta: CappedMeta(&self.meta),
                metrics: &self.metrics,
            },
        }
    }
}

struct CappedMeta<'a>(&'a BTreeMap<String, String>);

impl Serialize for CappedMeta<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(k, v)| (k.as_str(), truncate_meta_value(k, v))))
    }
}

fn truncate_meta_value<'a>(key: &str, value: &'a str) -> &'a str {
    match key {
        // `test.codeowners` is already capped JSON-safely in `codeowners.rs`.
        "test.codeowners" => value,
        "error.message" | "error.stack" => truncate_tail_utf16(value, MAX_META_VALUE_UTF16),
        _ => truncate_head_utf16(value, MAX_META_VALUE_UTF16),
    }
}

/// Keeps the first `max_units` UTF-16 code units without splitting a character or
/// surrogate pair.
fn truncate_head_utf16(s: &str, max_units: usize) -> &str {
    // Every Unicode scalar value has len_utf8() >= len_utf16().
    if s.len() <= max_units {
        return s;
    }
    let mut units = 0;
    for (idx, ch) in s.char_indices() {
        let next = units + ch.len_utf16();
        if next > max_units {
            return &s[..idx];
        }
        units = next;
    }
    s
}

/// Keeps the last `max_units` UTF-16 code units without splitting a character or
/// surrogate pair.
fn truncate_tail_utf16(s: &str, max_units: usize) -> &str {
    if s.len() <= max_units {
        return s;
    }
    let mut units = 0;
    let mut start = s.len();
    for (idx, ch) in s.char_indices().rev() {
        let next = units + ch.len_utf16();
        if next > max_units {
            return &s[start..];
        }
        units = next;
        start = idx;
    }
    s
}

#[derive(Serialize)]
struct Event<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    version: u32,
    content: Content<'a>,
}

#[derive(Serialize)]
struct Content<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    span_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<u64>,
    test_session_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_module_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_suite_id: Option<u64>,
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'a str,
    resource: &'a str,
    service: &'a str,
    start: i64,
    duration: i64,
    error: u8,
    meta: CappedMeta<'a>,
    metrics: &'a BTreeMap<String, f64>,
}

#[derive(Clone)]
pub struct Metadata {
    pub runtime_id: String,
    pub library_version: String,
    pub env: String,
    pub session_name: String,
}

#[derive(Serialize)]
struct Payload<'a> {
    version: u32,
    metadata: BTreeMap<&'a str, BTreeMap<&'a str, &'a str>>,
    events: Vec<Event<'a>>,
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn build_payload<'a>(metadata: &'a Metadata, spans: &'a [Span]) -> Payload<'a> {
    let mut all = BTreeMap::new();
    all.insert("language", "rust");
    all.insert(
        "runtime-id",
        truncate_head_utf16(&metadata.runtime_id, MAX_META_VALUE_UTF16),
    );
    all.insert(
        "library_version",
        truncate_head_utf16(&metadata.library_version, MAX_META_VALUE_UTF16),
    );
    all.insert("env", truncate_head_utf16(&metadata.env, MAX_META_VALUE_UTF16));
    let mut sections = BTreeMap::new();
    sections.insert("*", all);
    let session_name = truncate_head_utf16(&metadata.session_name, MAX_META_VALUE_UTF16);
    for kind in [Kind::Session, Kind::Module, Kind::Suite, Kind::Test] {
        sections.insert(kind.event_type(), BTreeMap::from([("test_session.name", session_name)]));
    }
    Payload {
        version: 1,
        metadata: sections,
        events: spans.iter().map(Span::event).collect(),
    }
}

/// Encoded byte length of a citestcycle MessagePack payload with zero events
/// (the shared envelope, metadata, and empty `events` array header).
pub(crate) fn encoded_payload_overhead(metadata: &Metadata) -> usize {
    let mut counter = ByteCounter(0);
    let _ = rmp_serde::encode::write_named(&mut counter, &build_payload(metadata, &[]));
    counter.0
}

/// Encoded byte length of a single span event inside a citestcycle payload's
/// `events` array.
pub(crate) fn encoded_event_size(span: &Span) -> usize {
    let mut counter = ByteCounter(0);
    let _ = rmp_serde::encode::write_named(&mut counter, &span.event());
    counter.0
}

/// A citestcycle MessagePack payload.
pub fn encode_payload(metadata: &Metadata, spans: &[Span]) -> Vec<u8> {
    rmp_serde::to_vec_named(&build_payload(metadata, spans)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_ids_by_event_type() {
        let mut test = Span::new(Kind::Test, "libtest.test", "s.t", "svc", 1);
        test.trace_id = 7;
        let suite = Span::new(Kind::Suite, "libtest.test_suite", "m.s", "svc", 1);
        let metadata = Metadata {
            runtime_id: "r".into(),
            library_version: "0".into(),
            env: "ci".into(),
            session_name: "unit".into(),
        };
        let payload: serde_json::Value = rmp_serde::from_slice(&encode_payload(&metadata, &[test, suite])).unwrap();
        assert_eq!(payload["metadata"]["*"]["language"], "rust");
        assert_eq!(payload["metadata"]["test"]["test_session.name"], "unit");
        assert_eq!(payload["events"][0]["content"]["trace_id"], 7);
        assert_eq!(payload["events"][0]["version"], 2);
        assert!(payload["events"][1]["content"].get("trace_id").is_none());
        assert!(payload["events"][1]["content"].get("test_suite_id").is_some());
    }

    #[test]
    fn truncates_utf16_head_and_tail_at_code_unit_boundaries() {
        // ASCII
        assert_eq!(truncate_head_utf16("abcdef", 4), "abcd");
        assert_eq!(truncate_tail_utf16("abcdef", 4), "cdef");

        // Multi-byte BMP characters (3 UTF-8 bytes, 1 UTF-16 code unit each):
        // 5,000 BMP chars = 15,000 UTF-8 bytes, still fits within 5,000 UTF-16 units.
        let bmp = "中".repeat(MAX_META_VALUE_UTF16);
        assert_eq!(truncate_head_utf16(&bmp, MAX_META_VALUE_UTF16), bmp);
        assert_eq!(truncate_tail_utf16(&bmp, MAX_META_VALUE_UTF16), bmp);
        let bmp_over = format!("A{bmp}Z");
        assert_eq!(
            truncate_head_utf16(&bmp_over, MAX_META_VALUE_UTF16),
            format!("A{}", "中".repeat(MAX_META_VALUE_UTF16 - 1))
        );
        assert_eq!(
            truncate_tail_utf16(&bmp_over, MAX_META_VALUE_UTF16),
            format!("{}Z", "中".repeat(MAX_META_VALUE_UTF16 - 1))
        );

        // 4-byte supplementary character (2 UTF-16 code units, surrogate pair) at boundary 4999/5000.
        let head_boundary = format!("{}😀tail", "a".repeat(MAX_META_VALUE_UTF16 - 1));
        let head_capped = truncate_head_utf16(&head_boundary, MAX_META_VALUE_UTF16);
        assert_eq!(head_capped.encode_utf16().count(), MAX_META_VALUE_UTF16 - 1);
        assert_eq!(head_capped, "a".repeat(MAX_META_VALUE_UTF16 - 1));

        let head_exact = format!("{}😀tail", "a".repeat(MAX_META_VALUE_UTF16 - 2));
        let head_exact_capped = truncate_head_utf16(&head_exact, MAX_META_VALUE_UTF16);
        assert_eq!(head_exact_capped.encode_utf16().count(), MAX_META_VALUE_UTF16);
        assert!(head_exact_capped.ends_with('😀'));

        let tail_boundary = format!("head😀{}", "z".repeat(MAX_META_VALUE_UTF16 - 1));
        let tail_capped = truncate_tail_utf16(&tail_boundary, MAX_META_VALUE_UTF16);
        assert_eq!(tail_capped.encode_utf16().count(), MAX_META_VALUE_UTF16 - 1);
        assert_eq!(tail_capped, "z".repeat(MAX_META_VALUE_UTF16 - 1));

        let tail_exact = format!("head😀{}", "z".repeat(MAX_META_VALUE_UTF16 - 2));
        let tail_exact_capped = truncate_tail_utf16(&tail_exact, MAX_META_VALUE_UTF16);
        assert_eq!(tail_exact_capped.encode_utf16().count(), MAX_META_VALUE_UTF16);
        assert!(tail_exact_capped.starts_with('😀'));
    }

    #[test]
    fn encodes_capped_meta_and_metadata_with_tail_errors_and_untouched_codeowners() {
        let mut span = Span::new(Kind::Test, "libtest.test", "s.t", "svc", 1);
        let msg_tail = format!("{}END_MSG", "m".repeat(MAX_META_VALUE_UTF16 - 7));
        let stack_tail = format!("{}END_STK", "s".repeat(MAX_META_VALUE_UTF16 - 7));
        let regular_head = format!("START_{}", "r".repeat(MAX_META_VALUE_UTF16 - 6));
        let codeowners = format!("[\"{}\"]", "o".repeat(MAX_META_VALUE_UTF16 + 50));

        span.set("error.message", format!("DROP_PREFIX_{msg_tail}"));
        span.set("error.stack", format!("DROP_PREFIX_{stack_tail}"));
        span.set("custom.tag", format!("{regular_head}_DROP_SUFFIX"));
        span.set("test.codeowners", codeowners.clone());

        let long_env = format!("env_{}", "e".repeat(MAX_META_VALUE_UTF16 + 100));
        let long_session = format!("sess_{}", "n".repeat(MAX_META_VALUE_UTF16 + 100));
        let metadata = Metadata {
            runtime_id: "r".into(),
            library_version: "0".into(),
            env: long_env,
            session_name: long_session,
        };

        let payload: serde_json::Value = rmp_serde::from_slice(&encode_payload(&metadata, &[span])).unwrap();
        let meta = &payload["events"][0]["content"]["meta"];
        assert_eq!(meta["error.message"], msg_tail);
        assert_eq!(meta["error.stack"], stack_tail);
        assert_eq!(meta["custom.tag"], regular_head);
        assert_eq!(meta["test.codeowners"], codeowners);

        let encoded_env = payload["metadata"]["*"]["env"].as_str().unwrap();
        let encoded_session = payload["metadata"]["test"]["test_session.name"].as_str().unwrap();
        assert_eq!(encoded_env.encode_utf16().count(), MAX_META_VALUE_UTF16);
        assert!(encoded_env.starts_with("env_"));
        assert_eq!(encoded_session.encode_utf16().count(), MAX_META_VALUE_UTF16);
        assert!(encoded_session.starts_with("sess_"));
    }
}
