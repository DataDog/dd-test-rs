// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Loopback HTTP receiver for Datadog APM V1 (`/v1.0/traces`) and V0.4 (`/v0.4/traces`) payloads.
//!
//! When an instrumented test binary uses an APM tracer (such as `datadog-opentelemetry`),
//! the tracer exports its APM spans to this receiver instead of a Datadog Agent. Each
//! received span is converted into a Test Optimization `span` event (`type: "span"`,
//! `version: 1`) and forwarded to `/api/v2/citestcycle` via the session's
//! [`crate::uploader::Uploader`].

use crate::event::{Kind, Span};
use dd_test_core::debug;
use flate2::read::GzDecoder;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const CONNECTION_READ_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_MSGPACK_DEPTH: usize = 64;

#[derive(Deserialize)]
struct V04Span {
    #[serde(default)]
    service: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    resource: String,
    #[serde(default, rename = "type")]
    span_type: String,
    #[serde(default)]
    trace_id: u64,
    #[serde(default)]
    span_id: u64,
    #[serde(default)]
    parent_id: u64,
    #[serde(default)]
    start: i64,
    #[serde(default)]
    duration: i64,
    #[serde(default)]
    error: i32,
    #[serde(default)]
    meta: BTreeMap<String, String>,
    #[serde(default)]
    metrics: BTreeMap<String, f64>,
}

pub struct ApmReceiver {
    url: String,
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl ApmReceiver {
    pub fn start(uploader: SyncSender<Span>) -> Result<ApmReceiver, String> {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("binding local APM trace receiver: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("reading local APM trace receiver address: {e}"))?;
        let url = format!("http://{addr}");
        let stop = Arc::new(AtomicBool::new(false));
        let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let accept_stop = Arc::clone(&stop);
        let accept_workers = Arc::clone(&workers);
        let accept_thread = std::thread::Builder::new()
            .name("dd-test-apm-receiver".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if accept_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        continue;
                    };
                    if accept_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let tx = uploader.clone();
                    let worker_stop = Arc::clone(&accept_stop);
                    if let Ok(handle) = std::thread::Builder::new()
                        .name("dd-test-apm-conn".into())
                        .spawn(move || handle_connection(stream, &tx, &worker_stop))
                    {
                        let mut list = accept_workers.lock().unwrap_or_else(|e| e.into_inner());
                        list.retain(|h| !h.is_finished());
                        list.push(handle);
                    }
                }
            })
            .map_err(|e| format!("spawning APM receiver thread: {e}"))?;

        debug!("local APM trace receiver listening at {url}");
        Ok(ApmReceiver {
            url,
            addr,
            stop,
            accept_thread: Some(accept_thread),
            workers,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Stops accepting new connections, drains active handlers, and drops all
    /// `SyncSender<Span>` clones held by receiver threads.
    pub fn stop(&mut self) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        // Wake `listener.incoming()` if it is blocked in accept().
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut list = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *list)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for ApmReceiver {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_connection(stream: TcpStream, uploader: &SyncSender<Span>, stop: &AtomicBool) {
    let _ = stream.set_read_timeout(Some(CONNECTION_READ_TIMEOUT));
    let mut reader = BufReader::new(stream);
    loop {
        let Some((method, path, body, close)) = read_http_request(&mut reader, stop) else {
            return;
        };
        let (status, content_type, reply_body) = dispatch(&method, &path, &body, uploader);
        let connection = if close || stop.load(Ordering::SeqCst) {
            "close"
        } else {
            "keep-alive"
        };
        let header = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {connection}\r\n\r\n",
            reply_body.len()
        );
        let stream = reader.get_mut();
        if stream.write_all(header.as_bytes()).is_err()
            || stream.write_all(reply_body.as_bytes()).is_err()
            || stream.flush().is_err()
        {
            return;
        }
        if close || stop.load(Ordering::SeqCst) {
            return;
        }
    }
}

fn dispatch(
    method: &str,
    path: &str,
    body: &[u8],
    uploader: &SyncSender<Span>,
) -> (&'static str, &'static str, &'static str) {
    let route = path.split('?').next().unwrap_or(path);
    match (method, route) {
        ("GET", "/info") => (
            "200 OK",
            "application/json",
            r#"{"endpoints":["/v1.0/traces","/v0.4/traces"]}"#,
        ),
        ("PUT" | "POST", "/v1.0/traces") => match decode_v1_traces(body) {
            Ok(spans) => {
                let count = spans.len();
                for span in spans {
                    let _ = uploader.send(span);
                }
                debug!("APM receiver forwarded {count} V1 span(s) to citestcycle uploader");
                ("200 OK", "application/json", r#"{"rate_by_service":{}}"#)
            }
            Err(error) => {
                debug!("APM receiver failed to decode /v1.0/traces payload: {error}");
                ("400 Bad Request", "application/json", r#"{"error":"bad payload"}"#)
            }
        },
        ("PUT" | "POST", "/v0.4/traces") => match decode_v04_traces(body) {
            Ok(spans) => {
                let count = spans.len();
                for span in spans {
                    let _ = uploader.send(span);
                }
                debug!("APM receiver forwarded {count} v0.4 span(s) to citestcycle uploader");
                ("200 OK", "application/json", r#"{"rate_by_service":{}}"#)
            }
            Err(error) => {
                debug!("APM receiver failed to decode /v0.4/traces payload: {error}");
                ("400 Bad Request", "application/json", r#"{"error":"bad payload"}"#)
            }
        },
        ("POST" | "PUT", "/telemetry/proxy/api/v2/apmtelemetry") => ("200 OK", "application/json", "{}"),
        _ => ("404 Not Found", "application/json", "{}"),
    }
}

fn decode_v04_traces(body: &[u8]) -> Result<Vec<Span>, String> {
    if body.is_empty() {
        return Ok(Vec::new());
    }
    let chunks: Vec<Vec<V04Span>> = rmp_serde::from_slice(body).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for chunk in chunks {
        for raw in chunk {
            let mut span = Span::new(Kind::Span, &raw.name, &raw.resource, &raw.service, raw.start);
            span.trace_id = raw.trace_id;
            span.span_id = raw.span_id;
            span.parent_id = raw.parent_id;
            span.span_type = (!raw.span_type.is_empty()).then_some(raw.span_type);
            span.duration = raw.duration;
            span.error = raw.error != 0;
            span.meta = raw.meta;
            span.metrics = raw.metrics;
            out.push(span);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Datadog APM V1 (`/v1.0/traces`) MessagePack decoder
//
// Matches `libdd-trace-utils` V1 wire format:
// - Integer-keyed maps for Payload (keys 2..=11), TraceChunk (keys 1..=7),
//   Span (keys 1..=16), SpanLink (keys 1..=5), and SpanEvent (keys 1..=3).
// - Payload-scoped streaming string intern table: index 0 is "", every
//   non-empty inline msgpack str takes the next sequential index, and uint
//   references resolve previously interned strings (including those found
//   inside skipped unknown fields).
// - Flat triplet attribute arrays: `[key, type_u8, value, ...]`, with typed
//   discriminants 1=String, 2=Bool, 3=Double, 4=Int64, 5=Bytes, 6=Array
//   (flat `[type, value]` pairs), 7=KeyValueList (flat `[k, type, v]` triplets).
// ---------------------------------------------------------------------------

mod v1_keys {
    // Top-level payload map keys
    pub const CONTAINER_ID: u8 = 2;
    pub const LANGUAGE_NAME: u8 = 3;
    pub const LANGUAGE_VERSION: u8 = 4;
    pub const TRACER_VERSION: u8 = 5;
    pub const RUNTIME_ID: u8 = 6;
    pub const ENV_REF: u8 = 7;
    pub const HOSTNAME_REF: u8 = 8;
    pub const APP_VERSION_REF: u8 = 9;
    pub const ATTRIBUTES: u8 = 10;
    pub const CHUNKS: u8 = 11;

    // Chunk map keys
    pub const CHUNK_PRIORITY: u8 = 1;
    pub const CHUNK_ORIGIN: u8 = 2;
    pub const CHUNK_ATTRIBUTES: u8 = 3;
    pub const CHUNK_SPANS: u8 = 4;
    pub const CHUNK_DROPPED_TRACE: u8 = 5;
    pub const CHUNK_TRACE_ID: u8 = 6;
    pub const CHUNK_SAMPLING_MECHANISM: u8 = 7;

    // Span map keys
    pub const SPAN_SERVICE: u8 = 1;
    pub const SPAN_NAME: u8 = 2;
    pub const SPAN_RESOURCE: u8 = 3;
    pub const SPAN_ID: u8 = 4;
    pub const SPAN_PARENT_ID: u8 = 5;
    pub const SPAN_START: u8 = 6;
    pub const SPAN_DURATION: u8 = 7;
    pub const SPAN_ERROR: u8 = 8;
    pub const SPAN_ATTRIBUTES: u8 = 9;
    pub const SPAN_TYPE: u8 = 10;
    pub const SPAN_LINKS: u8 = 11;
    pub const SPAN_EVENTS: u8 = 12;
    pub const SPAN_ENV: u8 = 13;
    pub const SPAN_VERSION: u8 = 14;
    pub const SPAN_COMPONENT: u8 = 15;
    pub const SPAN_KIND: u8 = 16;

    // Typed attribute discriminants
    pub const ANY_STRING: u8 = 1;
    pub const ANY_BOOL: u8 = 2;
    pub const ANY_DOUBLE: u8 = 3;
    pub const ANY_INT64: u8 = 4;
    pub const ANY_BYTES: u8 = 5;
    pub const ANY_ARRAY: u8 = 6;
    pub const ANY_KEY_VALUE_LIST: u8 = 7;
}

struct V1StringTable {
    seen: Vec<String>,
}

impl V1StringTable {
    fn new() -> Self {
        Self {
            seen: vec![String::new()],
        }
    }

    fn record(&mut self, s: &str) {
        if !s.is_empty() {
            self.seen.push(s.to_owned());
        }
    }

    fn resolve(&self, id: u64) -> Result<String, String> {
        usize::try_from(id)
            .ok()
            .and_then(|i| self.seen.get(i))
            .cloned()
            .ok_or_else(|| {
                format!(
                    "V1 string table reference out of range: id={id}, table_len={}",
                    self.seen.len()
                )
            })
    }
}

struct MsgPackReader<'a> {
    buf: &'a [u8],
}

impl<'a> MsgPackReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    fn peek(&self) -> Result<u8, String> {
        self.buf
            .first()
            .copied()
            .ok_or_else(|| "unexpected end of V1 msgpack payload".to_string())
    }

    fn read_u8_raw(&mut self) -> Result<u8, String> {
        let (&first, rest) = self
            .buf
            .split_first()
            .ok_or_else(|| "unexpected end of V1 msgpack payload".to_string())?;
        self.buf = rest;
        Ok(first)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], String> {
        if self.buf.len() < len {
            return Err(format!(
                "truncated V1 msgpack payload: need {len} bytes, have {}",
                self.buf.len()
            ));
        }
        let (head, tail) = self.buf.split_at(len);
        self.buf = tail;
        Ok(head)
    }

    fn read_u16_be(&mut self) -> Result<u16, String> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn read_u32_be(&mut self) -> Result<u32, String> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64_be(&mut self) -> Result<u64, String> {
        let b = self.read_bytes(8)?;
        Ok(u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn read_map_len(&mut self) -> Result<usize, String> {
        let marker = self.read_u8_raw()?;
        let len = match marker {
            0x80..=0x8f => (marker & 0x0f) as usize,
            0xde => self.read_u16_be()? as usize,
            0xdf => self.read_u32_be()? as usize,
            other => return Err(format!("expected V1 map marker, got 0x{other:02x}")),
        };
        Ok(len)
    }

    fn read_array_len(&mut self) -> Result<usize, String> {
        let marker = self.read_u8_raw()?;
        let len = match marker {
            0x90..=0x9f => (marker & 0x0f) as usize,
            0xdc => self.read_u16_be()? as usize,
            0xdd => self.read_u32_be()? as usize,
            other => return Err(format!("expected V1 array marker, got 0x{other:02x}")),
        };
        Ok(len)
    }

    fn read_uint(&mut self) -> Result<u64, String> {
        let marker = self.read_u8_raw()?;
        match marker {
            0x00..=0x7f => Ok(marker as u64),
            0xcc => Ok(self.read_u8_raw()? as u64),
            0xcd => Ok(self.read_u16_be()? as u64),
            0xce => Ok(self.read_u32_be()? as u64),
            0xcf => self.read_u64_be(),
            // Some encoders emit non-negative integers with signed markers
            0xd0 => u64::try_from(self.read_u8_raw()? as i8).map_err(|_| "negative uint".to_string()),
            0xd1 => u64::try_from(self.read_u16_be()? as i16).map_err(|_| "negative uint".to_string()),
            0xd2 => u64::try_from(self.read_u32_be()? as i32).map_err(|_| "negative uint".to_string()),
            0xd3 => u64::try_from(self.read_u64_be()? as i64).map_err(|_| "negative uint".to_string()),
            other => Err(format!("expected V1 uint marker, got 0x{other:02x}")),
        }
    }

    fn read_key_u8(&mut self) -> Result<u8, String> {
        let v = self.read_uint()?;
        u8::try_from(v).map_err(|_| format!("V1 map key {v} exceeds u8"))
    }

    fn read_sint(&mut self) -> Result<i64, String> {
        let marker = self.read_u8_raw()?;
        match marker {
            0x00..=0x7f => Ok(marker as i64),
            0xe0..=0xff => Ok((marker as i8) as i64),
            0xcc => Ok(self.read_u8_raw()? as i64),
            0xcd => Ok(self.read_u16_be()? as i64),
            0xce => Ok(self.read_u32_be()? as i64),
            0xcf => i64::try_from(self.read_u64_be()?).map_err(|_| "V1 u64 exceeds i64::MAX".to_string()),
            0xd0 => Ok((self.read_u8_raw()? as i8) as i64),
            0xd1 => Ok((self.read_u16_be()? as i16) as i64),
            0xd2 => Ok((self.read_u32_be()? as i32) as i64),
            0xd3 => Ok(self.read_u64_be()? as i64),
            other => Err(format!("expected V1 int marker, got 0x{other:02x}")),
        }
    }

    fn read_bool(&mut self) -> Result<bool, String> {
        match self.read_u8_raw()? {
            0xc2 => Ok(false),
            0xc3 => Ok(true),
            other => Err(format!("expected V1 bool marker, got 0x{other:02x}")),
        }
    }

    fn read_double(&mut self) -> Result<f64, String> {
        match self.read_u8_raw()? {
            0xca => Ok(f64::from(f32::from_bits(self.read_u32_be()?))),
            0xcb => Ok(f64::from_bits(self.read_u64_be()?)),
            other => Err(format!("expected V1 float marker, got 0x{other:02x}")),
        }
    }

    fn read_bin(&mut self) -> Result<&'a [u8], String> {
        let marker = self.read_u8_raw()?;
        let len = match marker {
            0xc4 => self.read_u8_raw()? as usize,
            0xc5 => self.read_u16_be()? as usize,
            0xc6 => self.read_u32_be()? as usize,
            other => return Err(format!("expected V1 bin marker, got 0x{other:02x}")),
        };
        self.read_bytes(len)
    }

    fn read_str_lossy(&mut self) -> Result<String, String> {
        let marker = self.read_u8_raw()?;
        let len = match marker {
            0xa0..=0xbf => (marker & 0x1f) as usize,
            0xd9 => self.read_u8_raw()? as usize,
            0xda => self.read_u16_be()? as usize,
            0xdb => self.read_u32_be()? as usize,
            other => return Err(format!("expected V1 str marker, got 0x{other:02x}")),
        };
        let bytes = self.read_bytes(len)?;
        Ok(repair_utf8(bytes))
    }

    fn read_interned_string(&mut self, table: &mut V1StringTable) -> Result<String, String> {
        match self.peek()? {
            0xa0..=0xbf | 0xd9 | 0xda | 0xdb => {
                let s = self.read_str_lossy()?;
                table.record(&s);
                Ok(s)
            }
            0x00..=0x7f | 0xcc | 0xcd | 0xce | 0xcf => {
                let id = self.read_uint()?;
                table.resolve(id)
            }
            other => Err(format!("unexpected V1 interned string marker 0x{other:02x}")),
        }
    }

    /// Consumes any msgpack value, harvesting every non-empty inline string into `table`
    /// so back-references in later fields remain aligned with the producer's string table.
    fn skip_value(&mut self, table: &mut V1StringTable, depth: usize) -> Result<(), String> {
        if depth > MAX_MSGPACK_DEPTH {
            return Err("V1 msgpack nesting depth exceeded".to_string());
        }
        let marker = self.peek()?;
        match marker {
            0x00..=0x7f | 0xe0..=0xff | 0xc0 | 0xc2 | 0xc3 => {
                let _ = self.read_u8_raw()?;
            }
            0xcc | 0xd0 => {
                let _ = self.read_u8_raw()?;
                let _ = self.read_bytes(1)?;
            }
            0xcd | 0xd1 => {
                let _ = self.read_u8_raw()?;
                let _ = self.read_bytes(2)?;
            }
            0xce | 0xd2 | 0xca => {
                let _ = self.read_u8_raw()?;
                let _ = self.read_bytes(4)?;
            }
            0xcf | 0xd3 | 0xcb => {
                let _ = self.read_u8_raw()?;
                let _ = self.read_bytes(8)?;
            }
            0xa0..=0xbf | 0xd9 | 0xda | 0xdb => {
                let s = self.read_str_lossy()?;
                table.record(&s);
            }
            0xc4..=0xc6 => {
                let _ = self.read_bin()?;
            }
            0x90..=0x9f | 0xdc | 0xdd => {
                let len = self.read_array_len()?;
                for _ in 0..len {
                    self.skip_value(table, depth + 1)?;
                }
            }
            0x80..=0x8f | 0xde | 0xdf => {
                let len = self.read_map_len()?;
                for _ in 0..len {
                    self.skip_value(table, depth + 1)?;
                    self.skip_value(table, depth + 1)?;
                }
            }
            0xd4 => {
                let _ = self.read_bytes(3)?;
            }
            0xd5 => {
                let _ = self.read_bytes(4)?;
            }
            0xd6 => {
                let _ = self.read_bytes(6)?;
            }
            0xd7 => {
                let _ = self.read_bytes(10)?;
            }
            0xd8 => {
                let _ = self.read_bytes(18)?;
            }
            0xc7 => {
                let _ = self.read_u8_raw()?;
                let len = self.read_u8_raw()? as usize;
                let _ = self.read_bytes(1 + len)?;
            }
            0xc8 => {
                let _ = self.read_u8_raw()?;
                let len = self.read_u16_be()? as usize;
                let _ = self.read_bytes(1 + len)?;
            }
            0xc9 => {
                let _ = self.read_u8_raw()?;
                let len = self.read_u32_be()? as usize;
                let _ = self.read_bytes(1 + len)?;
            }
            other => return Err(format!("unsupported V1 msgpack marker 0x{other:02x}")),
        }
        Ok(())
    }
}

fn repair_utf8(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(valid) => valid.to_owned(),
        Err(_) => {
            let mut repaired = String::with_capacity(bytes.len());
            for chunk in bytes.utf8_chunks() {
                repaired.push_str(chunk.valid());
                for _ in chunk.invalid() {
                    repaired.push(char::REPLACEMENT_CHARACTER);
                }
            }
            repaired
        }
    }
}

#[derive(Default)]
struct V1FlatAttrs {
    meta: BTreeMap<String, String>,
    metrics: BTreeMap<String, f64>,
}

fn read_v1_attributes_map(
    reader: &mut MsgPackReader<'_>,
    table: &mut V1StringTable,
    prefix: Option<&str>,
    out: &mut V1FlatAttrs,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_MSGPACK_DEPTH {
        return Err("V1 attribute nesting depth exceeded".to_string());
    }
    let flat_len = reader.read_array_len()?;
    if flat_len % 3 != 0 {
        return Err(format!(
            "V1 attributes flat array length {flat_len} is not a multiple of 3"
        ));
    }
    for _ in 0..(flat_len / 3) {
        let key = reader.read_interned_string(table)?;
        let full_key = match prefix {
            Some(p) => format!("{p}.{key}"),
            None => key,
        };
        read_v1_typed_value(reader, table, &full_key, out, depth + 1)?;
    }
    Ok(())
}

fn read_v1_typed_value(
    reader: &mut MsgPackReader<'_>,
    table: &mut V1StringTable,
    key: &str,
    out: &mut V1FlatAttrs,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_MSGPACK_DEPTH {
        return Err("V1 attribute nesting depth exceeded".to_string());
    }
    let ty = reader.read_key_u8()?;
    match ty {
        v1_keys::ANY_STRING => {
            let val = reader.read_interned_string(table)?;
            out.meta.insert(key.to_string(), val);
        }
        v1_keys::ANY_BOOL => {
            let b = reader.read_bool()?;
            out.meta
                .insert(key.to_string(), if b { "true" } else { "false" }.to_string());
        }
        v1_keys::ANY_DOUBLE => {
            let f = reader.read_double()?;
            out.metrics.insert(key.to_string(), f);
        }
        v1_keys::ANY_INT64 => {
            let i = reader.read_sint()?;
            out.metrics.insert(key.to_string(), i as f64);
        }
        v1_keys::ANY_BYTES => {
            // `citestcycle` v1 `span` schema has `meta` (strings) and `metrics` (f64) only.
            let _ = reader.read_bin()?;
        }
        v1_keys::ANY_ARRAY => {
            let flat_len = reader.read_array_len()?;
            if flat_len % 2 != 0 {
                return Err(format!("V1 attribute array length {flat_len} is not a multiple of 2"));
            }
            for idx in 0..(flat_len / 2) {
                let item_key = format!("{key}.{idx}");
                read_v1_typed_value(reader, table, &item_key, out, depth + 1)?;
            }
        }
        v1_keys::ANY_KEY_VALUE_LIST => {
            read_v1_attributes_map(reader, table, Some(key), out, depth + 1)?;
        }
        other => return Err(format!("unknown V1 AnyValue type discriminant: {other}")),
    }
    Ok(())
}

struct V1RawSpan {
    service: String,
    name: String,
    resource: String,
    span_type: String,
    span_id: u64,
    parent_id: u64,
    start: i64,
    duration: i64,
    error: bool,
    env: String,
    version: String,
    component: String,
    span_kind: Option<&'static str>,
    attrs: V1FlatAttrs,
}

fn span_kind_to_meta(kind: u32) -> Option<&'static str> {
    match kind {
        0 => None,
        1 => Some("internal"),
        2 => Some("server"),
        3 => Some("client"),
        4 => Some("producer"),
        5 => Some("consumer"),
        _ => Some("internal"),
    }
}

fn decode_v1_span(reader: &mut MsgPackReader<'_>, table: &mut V1StringTable) -> Result<V1RawSpan, String> {
    let map_len = reader.read_map_len()?;
    let mut span = V1RawSpan {
        service: String::new(),
        name: String::new(),
        resource: String::new(),
        span_type: String::new(),
        span_id: 0,
        parent_id: 0,
        start: 0,
        duration: 0,
        error: false,
        env: String::new(),
        version: String::new(),
        component: String::new(),
        span_kind: None,
        attrs: V1FlatAttrs::default(),
    };
    let mut has_span_id = false;
    let mut has_start = false;

    for _ in 0..map_len {
        let key = reader.read_key_u8()?;
        match key {
            v1_keys::SPAN_SERVICE => span.service = reader.read_interned_string(table)?,
            v1_keys::SPAN_NAME => span.name = reader.read_interned_string(table)?,
            v1_keys::SPAN_RESOURCE => span.resource = reader.read_interned_string(table)?,
            v1_keys::SPAN_ID => {
                span.span_id = reader.read_uint()?;
                has_span_id = true;
            }
            v1_keys::SPAN_PARENT_ID => span.parent_id = reader.read_uint()?,
            v1_keys::SPAN_START => {
                let raw = reader.read_uint()?;
                span.start = i64::try_from(raw).map_err(|_| format!("V1 span start {raw} exceeds i64::MAX"))?;
                has_start = true;
            }
            v1_keys::SPAN_DURATION => {
                let raw = reader.read_uint()?;
                span.duration = i64::try_from(raw).map_err(|_| format!("V1 span duration {raw} exceeds i64::MAX"))?;
            }
            v1_keys::SPAN_ERROR => span.error = reader.read_bool()?,
            v1_keys::SPAN_ATTRIBUTES => read_v1_attributes_map(reader, table, None, &mut span.attrs, 0)?,
            v1_keys::SPAN_TYPE => span.span_type = reader.read_interned_string(table)?,
            v1_keys::SPAN_LINKS | v1_keys::SPAN_EVENTS => reader.skip_value(table, 0)?,
            v1_keys::SPAN_ENV => span.env = reader.read_interned_string(table)?,
            v1_keys::SPAN_VERSION => span.version = reader.read_interned_string(table)?,
            v1_keys::SPAN_COMPONENT => span.component = reader.read_interned_string(table)?,
            v1_keys::SPAN_KIND => {
                let kind = u32::try_from(reader.read_uint()?).map_err(|_| "V1 span_kind exceeds u32".to_string())?;
                span.span_kind = span_kind_to_meta(kind);
            }
            _ => reader.skip_value(table, 0)?,
        }
    }

    if !has_span_id {
        return Err("V1 span is missing span_id".to_string());
    }
    if !has_start {
        return Err("V1 span is missing start".to_string());
    }
    Ok(span)
}

struct V1RawChunk {
    trace_id: [u8; 16],
    priority: Option<i32>,
    origin: String,
    sampling_mechanism: Option<u32>,
    attrs: V1FlatAttrs,
    spans: Vec<V1RawSpan>,
}

fn decode_v1_chunk(reader: &mut MsgPackReader<'_>, table: &mut V1StringTable) -> Result<V1RawChunk, String> {
    let map_len = reader.read_map_len()?;
    let mut chunk = V1RawChunk {
        trace_id: [0u8; 16],
        priority: None,
        origin: String::new(),
        sampling_mechanism: None,
        attrs: V1FlatAttrs::default(),
        spans: Vec::new(),
    };
    let mut saw_trace_id = false;
    let mut saw_spans = false;

    for _ in 0..map_len {
        let key = reader.read_key_u8()?;
        match key {
            v1_keys::CHUNK_PRIORITY => {
                let v = reader.read_sint()?;
                chunk.priority = Some(i32::try_from(v).map_err(|_| format!("V1 chunk priority {v} exceeds i32"))?);
            }
            v1_keys::CHUNK_ORIGIN => chunk.origin = reader.read_interned_string(table)?,
            v1_keys::CHUNK_ATTRIBUTES => read_v1_attributes_map(reader, table, None, &mut chunk.attrs, 0)?,
            v1_keys::CHUNK_SPANS => {
                let count = reader.read_array_len()?;
                chunk.spans.reserve(count.min(4096));
                for _ in 0..count {
                    chunk.spans.push(decode_v1_span(reader, table)?);
                }
                saw_spans = true;
            }
            v1_keys::CHUNK_DROPPED_TRACE => {
                let _ = reader.read_bool()?;
            }
            v1_keys::CHUNK_TRACE_ID => {
                let bytes = reader.read_bin()?;
                if bytes.len() != 16 {
                    return Err(format!("V1 chunk trace_id must be 16 bytes, got {}", bytes.len()));
                }
                chunk.trace_id.copy_from_slice(bytes);
                saw_trace_id = true;
            }
            v1_keys::CHUNK_SAMPLING_MECHANISM => {
                let v = reader.read_uint()?;
                chunk.sampling_mechanism =
                    Some(u32::try_from(v).map_err(|_| format!("V1 chunk sampling_mechanism {v} exceeds u32"))?);
            }
            _ => reader.skip_value(table, 0)?,
        }
    }

    if !saw_trace_id {
        return Err("V1 chunk is missing trace_id".to_string());
    }
    if !saw_spans {
        return Err("V1 chunk is missing spans array".to_string());
    }
    Ok(chunk)
}

pub(crate) fn decode_v1_traces(body: &[u8]) -> Result<Vec<Span>, String> {
    if body.is_empty() {
        return Ok(Vec::new());
    }
    let mut reader = MsgPackReader::new(body);
    let mut table = V1StringTable::new();

    let map_len = reader.read_map_len()?;
    let mut payload_env = String::new();
    let mut payload_hostname = String::new();
    let mut payload_app_version = String::new();
    let mut payload_attrs = V1FlatAttrs::default();
    let mut chunks = Vec::new();
    let mut saw_chunks = false;

    for _ in 0..map_len {
        let key = reader.read_key_u8()?;
        match key {
            v1_keys::CONTAINER_ID
            | v1_keys::LANGUAGE_NAME
            | v1_keys::LANGUAGE_VERSION
            | v1_keys::TRACER_VERSION
            | v1_keys::RUNTIME_ID => {
                let _ = reader.read_interned_string(&mut table)?;
            }
            v1_keys::ENV_REF => payload_env = reader.read_interned_string(&mut table)?,
            v1_keys::HOSTNAME_REF => payload_hostname = reader.read_interned_string(&mut table)?,
            v1_keys::APP_VERSION_REF => payload_app_version = reader.read_interned_string(&mut table)?,
            v1_keys::ATTRIBUTES => read_v1_attributes_map(&mut reader, &mut table, None, &mut payload_attrs, 0)?,
            v1_keys::CHUNKS => {
                let count = reader.read_array_len()?;
                chunks.reserve(count.min(4096));
                for _ in 0..count {
                    chunks.push(decode_v1_chunk(&mut reader, &mut table)?);
                }
                saw_chunks = true;
            }
            _ => reader.skip_value(&mut table, 0)?,
        }
    }

    if !saw_chunks {
        return Err("V1 payload is missing the chunks field".to_string());
    }

    let mut out = Vec::new();
    for chunk in chunks {
        let trace_id_high = u64::from_be_bytes([
            chunk.trace_id[0],
            chunk.trace_id[1],
            chunk.trace_id[2],
            chunk.trace_id[3],
            chunk.trace_id[4],
            chunk.trace_id[5],
            chunk.trace_id[6],
            chunk.trace_id[7],
        ]);
        let trace_id_low = u64::from_be_bytes([
            chunk.trace_id[8],
            chunk.trace_id[9],
            chunk.trace_id[10],
            chunk.trace_id[11],
            chunk.trace_id[12],
            chunk.trace_id[13],
            chunk.trace_id[14],
            chunk.trace_id[15],
        ]);

        for raw in chunk.spans {
            let mut span = Span::new(Kind::Span, &raw.name, &raw.resource, &raw.service, raw.start);
            span.trace_id = trace_id_low;
            span.span_id = raw.span_id;
            span.parent_id = raw.parent_id;
            span.span_type = (!raw.span_type.is_empty()).then_some(raw.span_type);
            span.duration = raw.duration;
            span.error = raw.error;
            span.meta = raw.attrs.meta;
            span.metrics = raw.attrs.metrics;

            // Merge promoted chunk-level attributes (without overriding explicit span attributes).
            for (k, v) in &chunk.attrs.meta {
                span.meta.entry(k.clone()).or_insert_with(|| v.clone());
            }
            for (k, v) in &chunk.attrs.metrics {
                span.metrics.entry(k.clone()).or_insert(*v);
            }
            if !chunk.origin.is_empty() {
                span.meta
                    .entry("_dd.origin".to_string())
                    .or_insert_with(|| chunk.origin.clone());
            }
            if let Some(priority) = chunk.priority {
                span.metrics
                    .entry("_sampling_priority_v1".to_string())
                    .or_insert(priority as f64);
            }
            if let Some(mechanism) = chunk.sampling_mechanism {
                span.meta
                    .entry("_dd.p.dm".to_string())
                    .or_insert_with(|| format!("-{mechanism}"));
            }
            if trace_id_high != 0 {
                span.meta
                    .entry("_dd.p.tid".to_string())
                    .or_insert_with(|| format!("{trace_id_high:016x}"));
            }

            // Merge promoted span-level and payload-level metadata.
            let env = if !raw.env.is_empty() {
                raw.env.as_str()
            } else {
                payload_env.as_str()
            };
            if !env.is_empty() {
                span.meta.entry("env".to_string()).or_insert_with(|| env.to_string());
            }
            let version = if !raw.version.is_empty() {
                raw.version.as_str()
            } else {
                payload_app_version.as_str()
            };
            if !version.is_empty() {
                span.meta
                    .entry("version".to_string())
                    .or_insert_with(|| version.to_string());
            }
            if !raw.component.is_empty() {
                span.meta
                    .entry("component".to_string())
                    .or_insert_with(|| raw.component.clone());
            }
            if let Some(kind) = raw.span_kind {
                span.meta
                    .entry("span.kind".to_string())
                    .or_insert_with(|| kind.to_string());
            }
            if !payload_hostname.is_empty() {
                span.meta
                    .entry("_dd.hostname".to_string())
                    .or_insert_with(|| payload_hostname.clone());
            }
            for (k, v) in &payload_attrs.meta {
                span.meta.entry(k.clone()).or_insert_with(|| v.clone());
            }
            for (k, v) in &payload_attrs.metrics {
                span.metrics.entry(k.clone()).or_insert(*v);
            }

            out.push(span);
        }
    }
    Ok(out)
}

fn read_line_with_stop<R: BufRead>(reader: &mut R, buf: &mut String, stop: &AtomicBool) -> Option<usize> {
    buf.clear();
    loop {
        match reader.read_line(buf) {
            Ok(0) => return (!buf.is_empty()).then_some(buf.len()),
            Ok(_) => return Some(buf.len()),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                if stop.load(Ordering::SeqCst) {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

fn read_exact_with_stop(reader: &mut BufReader<TcpStream>, buf: &mut [u8], stop: &AtomicBool) -> bool {
    let mut offset = 0;
    while offset < buf.len() {
        match reader.read(&mut buf[offset..]) {
            Ok(0) => return false,
            Ok(n) => offset += n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                if stop.load(Ordering::SeqCst) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

fn read_http_request(reader: &mut BufReader<TcpStream>, stop: &AtomicBool) -> Option<(String, String, Vec<u8>, bool)> {
    let mut line = String::new();
    read_line_with_stop(reader, &mut line, stop)?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut content_length: usize = 0;
    let mut chunked = false;
    let mut gzip = false;
    let mut close = false;
    loop {
        read_line_with_stop(reader, &mut line, stop)?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().ok()?;
            } else if name.eq_ignore_ascii_case("transfer-encoding") && value.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            } else if name.eq_ignore_ascii_case("content-encoding") && value.to_ascii_lowercase().contains("gzip") {
                gzip = true;
            } else if name.eq_ignore_ascii_case("connection") && value.eq_ignore_ascii_case("close") {
                close = true;
            }
        }
    }

    let mut body = if chunked {
        read_chunked_body(reader, stop)?
    } else {
        if content_length > MAX_BODY_BYTES {
            return None;
        }
        let mut buf = vec![0u8; content_length];
        if !read_exact_with_stop(reader, &mut buf, stop) {
            return None;
        }
        buf
    };

    if gzip {
        body = gunzip_bounded(&body, MAX_BODY_BYTES)?;
    }

    Some((method, path, body, close))
}

fn gunzip_bounded(compressed: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    let mut decoded = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    GzDecoder::new(compressed).take(limit).read_to_end(&mut decoded).ok()?;
    if decoded.len() > max_bytes {
        return None;
    }
    Some(decoded)
}

fn read_chunked_body(reader: &mut BufReader<TcpStream>, stop: &AtomicBool) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut line = String::new();
    loop {
        read_line_with_stop(reader, &mut line, stop)?;
        let size_hex = line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(size_hex, 16).ok()?;
        if size == 0 {
            // Drain trailer lines until empty line.
            loop {
                read_line_with_stop(reader, &mut line, stop)?;
                if line.trim().is_empty() {
                    break;
                }
            }
            return Some(out);
        }
        if out.len().saturating_add(size) > MAX_BODY_BYTES {
            return None;
        }
        let start = out.len();
        out.resize(start + size, 0);
        if !read_exact_with_stop(reader, &mut out[start..], stop) {
            return None;
        }
        // Trailing CRLF after chunk payload.
        let mut crlf = [0u8; 2];
        if !read_exact_with_stop(reader, &mut crlf, stop) {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;
    use std::sync::mpsc;

    #[derive(Serialize)]
    struct RawSpan<'a> {
        service: &'a str,
        name: &'a str,
        resource: &'a str,
        #[serde(rename = "type")]
        span_type: &'a str,
        trace_id: u64,
        span_id: u64,
        parent_id: u64,
        start: i64,
        duration: i64,
        error: i32,
        meta: BTreeMap<&'a str, &'a str>,
        metrics: BTreeMap<&'a str, f64>,
    }

    fn mp_fixmap(buf: &mut Vec<u8>, len: u8) {
        assert!(len < 16);
        buf.push(0x80 | len);
    }

    fn mp_fixarray(buf: &mut Vec<u8>, len: u8) {
        assert!(len < 16);
        buf.push(0x90 | len);
    }

    fn mp_str(buf: &mut Vec<u8>, s: &str) {
        assert!(s.len() < 32);
        buf.push(0xa0 | (s.len() as u8));
        buf.extend_from_slice(s.as_bytes());
    }

    fn mp_u64(buf: &mut Vec<u8>, v: u64) {
        buf.push(0xcf);
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn mp_bin(buf: &mut Vec<u8>, bytes: &[u8]) {
        assert!(bytes.len() <= u8::MAX as usize);
        buf.push(0xc4);
        buf.push(bytes.len() as u8);
        buf.extend_from_slice(bytes);
    }

    #[test]
    fn info_endpoint_advertises_v1_and_v04() {
        let (tx, _rx) = mpsc::sync_channel(4);
        let mut receiver = ApmReceiver::start(tx).unwrap();
        let mut stream = TcpStream::connect(receiver.addr).unwrap();
        stream
            .write_all(b"GET /info HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        receiver.stop();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("\"/v1.0/traces\""), "{response}");
        assert!(response.contains("\"/v0.4/traces\""), "{response}");
    }

    #[test]
    fn receives_v04_msgpack_spans_and_forwards_to_uploader() {
        let (tx, rx) = mpsc::sync_channel(16);
        let mut receiver = ApmReceiver::start(tx).unwrap();
        let addr = receiver.addr;

        let payload = rmp_serde::to_vec_named(&vec![vec![RawSpan {
            service: "checkout",
            name: "http.request",
            resource: "GET /orders",
            span_type: "web",
            trace_id: 12345,
            span_id: 67890,
            parent_id: 11111,
            start: 1000,
            duration: 500,
            error: 1,
            meta: BTreeMap::from([("http.method", "GET")]),
            metrics: BTreeMap::from([("_sampling_priority_v1", 1.0)]),
        }]])
        .unwrap();

        let mut stream = TcpStream::connect(addr).unwrap();
        let request = format!(
            "PUT /v0.4/traces HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/msgpack\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        stream.write_all(&payload).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("rate_by_service"), "{response}");

        receiver.stop();
        let span = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(span.kind, Kind::Span);
        assert_eq!(span.trace_id, 12345);
        assert_eq!(span.span_id, 67890);
        assert_eq!(span.parent_id, 11111);
        assert_eq!(span.span_type.as_deref(), Some("web"));
        assert_eq!(span.service, "checkout");
        assert_eq!(span.name, "http.request");
        assert_eq!(span.resource, "GET /orders");
        assert!(span.error);
        assert_eq!(span.meta.get("http.method").map(String::as_str), Some("GET"));
        assert_eq!(span.metrics.get("_sampling_priority_v1"), Some(&1.0));
    }

    #[test]
    fn receives_v1_msgpack_spans_with_string_interning_typed_attrs_and_128bit_trace_id() {
        let (tx, rx) = mpsc::sync_channel(16);
        let mut receiver = ApmReceiver::start(tx).unwrap();
        let addr = receiver.addr;

        // Build a V1 payload matching libdd-trace-utils wire layout:
        // String table indices assigned in wire order:
        // 0: "" (reserved)
        // 1: "staging" (payload env)
        // 2: "ciapp-test" (chunk origin)
        // 3: "checkout" (span1 service)
        // 4: "http.request" (span1 name)
        // 5: "GET /orders" (span1 resource)
        // 6: "web" (span1 type)
        // 7: "http.method"
        // 8: "GET"
        // 9: "http.status_code"
        // 10: "is_retry"
        // 11: "ratio"
        // 12: "tags"
        // 13: "a"
        // 14: "nested"
        // 15: "k"
        // 16: "v"
        // 17: "db.query" (span2 name)
        let mut payload = Vec::new();
        mp_fixmap(&mut payload, 2); // payload: env + chunks
        payload.push(v1_keys::ENV_REF);
        mp_str(&mut payload, "staging"); // id 1
        payload.push(v1_keys::CHUNKS);
        mp_fixarray(&mut payload, 1);

        // Chunk 0
        mp_fixmap(&mut payload, 5);
        payload.push(v1_keys::CHUNK_TRACE_ID);
        let mut tid = [0u8; 16];
        tid[0..8].copy_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());
        tid[8..16].copy_from_slice(&0x1122_3344_5566_7788u64.to_be_bytes());
        mp_bin(&mut payload, &tid);
        payload.push(v1_keys::CHUNK_PRIORITY);
        payload.push(1); // fixint +1
        payload.push(v1_keys::CHUNK_ORIGIN);
        mp_str(&mut payload, "ciapp-test"); // id 2
        payload.push(v1_keys::CHUNK_SAMPLING_MECHANISM);
        payload.push(4); // fixint 4 -> "-4"
        payload.push(v1_keys::CHUNK_SPANS);
        mp_fixarray(&mut payload, 2);

        // Span 1
        mp_fixmap(&mut payload, 11);
        payload.push(v1_keys::SPAN_SERVICE);
        mp_str(&mut payload, "checkout"); // id 3
        payload.push(v1_keys::SPAN_NAME);
        mp_str(&mut payload, "http.request"); // id 4
        payload.push(v1_keys::SPAN_RESOURCE);
        mp_str(&mut payload, "GET /orders"); // id 5
        payload.push(v1_keys::SPAN_ID);
        mp_u64(&mut payload, 1001);
        payload.push(v1_keys::SPAN_PARENT_ID);
        mp_u64(&mut payload, 999);
        payload.push(v1_keys::SPAN_START);
        mp_u64(&mut payload, 1_700_000_000_000_000_000);
        payload.push(v1_keys::SPAN_DURATION);
        mp_u64(&mut payload, 500_000);
        payload.push(v1_keys::SPAN_ERROR);
        payload.push(0xc3); // true
        payload.push(v1_keys::SPAN_TYPE);
        mp_str(&mut payload, "web"); // id 6
        payload.push(v1_keys::SPAN_KIND);
        payload.push(2); // Server
        payload.push(v1_keys::SPAN_ATTRIBUTES);
        // 6 entries * 3 = 18 -> array16
        payload.push(0xdc);
        payload.extend_from_slice(&(18u16).to_be_bytes());
        // 1: http.method = "GET"
        mp_str(&mut payload, "http.method"); // id 7
        payload.push(v1_keys::ANY_STRING);
        mp_str(&mut payload, "GET"); // id 8
                                     // 2: http.status_code = 200 (Int64)
        mp_str(&mut payload, "http.status_code"); // id 9
        payload.push(v1_keys::ANY_INT64);
        payload.push(0xcc);
        payload.push(200);
        // 3: is_retry = true (Bool)
        mp_str(&mut payload, "is_retry"); // id 10
        payload.push(v1_keys::ANY_BOOL);
        payload.push(0xc3);
        // 4: ratio = 0.75 (Double f64)
        mp_str(&mut payload, "ratio"); // id 11
        payload.push(v1_keys::ANY_DOUBLE);
        payload.push(0xcb);
        payload.extend_from_slice(&0.75f64.to_be_bytes());
        // 5: tags = ["a", 42] (Array of 2 items -> flat len 4)
        mp_str(&mut payload, "tags"); // id 12
        payload.push(v1_keys::ANY_ARRAY);
        mp_fixarray(&mut payload, 4);
        payload.push(v1_keys::ANY_STRING);
        mp_str(&mut payload, "a"); // id 13
        payload.push(v1_keys::ANY_INT64);
        payload.push(42);
        // 6: nested = { k: "v" } (KeyValueList -> flat len 3)
        mp_str(&mut payload, "nested"); // id 14
        payload.push(v1_keys::ANY_KEY_VALUE_LIST);
        mp_fixarray(&mut payload, 3);
        mp_str(&mut payload, "k"); // id 15
        payload.push(v1_keys::ANY_STRING);
        mp_str(&mut payload, "v"); // id 16

        // Span 2: back-references service id=3 ("checkout") and env inherited from payload
        mp_fixmap(&mut payload, 5);
        payload.push(v1_keys::SPAN_SERVICE);
        payload.push(3); // interned ref -> "checkout"
        payload.push(v1_keys::SPAN_NAME);
        mp_str(&mut payload, "db.query"); // id 17
        payload.push(v1_keys::SPAN_ID);
        mp_u64(&mut payload, 1002);
        payload.push(v1_keys::SPAN_PARENT_ID);
        mp_u64(&mut payload, 1001);
        payload.push(v1_keys::SPAN_START);
        mp_u64(&mut payload, 1_700_000_000_000_100_000);

        let mut stream = TcpStream::connect(addr).unwrap();
        let request = format!(
            "POST /v1.0/traces HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/msgpack\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        stream.write_all(&payload).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");

        receiver.stop();
        let s1 = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let s2 = rx.recv_timeout(Duration::from_secs(1)).unwrap();

        assert_eq!(s1.kind, Kind::Span);
        assert_eq!(s1.trace_id, 0x1122_3344_5566_7788);
        assert_eq!(s1.span_id, 1001);
        assert_eq!(s1.parent_id, 999);
        assert_eq!(s1.service, "checkout");
        assert_eq!(s1.name, "http.request");
        assert_eq!(s1.resource, "GET /orders");
        assert_eq!(s1.span_type.as_deref(), Some("web"));
        assert!(s1.error);
        assert_eq!(s1.meta.get("env").map(String::as_str), Some("staging"));
        assert_eq!(s1.meta.get("_dd.origin").map(String::as_str), Some("ciapp-test"));
        assert_eq!(s1.meta.get("_dd.p.dm").map(String::as_str), Some("-4"));
        assert_eq!(s1.meta.get("_dd.p.tid").map(String::as_str), Some("0102030405060708"));
        assert_eq!(s1.meta.get("span.kind").map(String::as_str), Some("server"));
        assert_eq!(s1.meta.get("http.method").map(String::as_str), Some("GET"));
        assert_eq!(s1.meta.get("is_retry").map(String::as_str), Some("true"));
        assert_eq!(s1.meta.get("tags.0").map(String::as_str), Some("a"));
        assert_eq!(s1.meta.get("nested.k").map(String::as_str), Some("v"));
        assert_eq!(s1.metrics.get("_sampling_priority_v1"), Some(&1.0));
        assert_eq!(s1.metrics.get("http.status_code"), Some(&200.0));
        assert_eq!(s1.metrics.get("ratio"), Some(&0.75));
        assert_eq!(s1.metrics.get("tags.1"), Some(&42.0));

        assert_eq!(s2.trace_id, 0x1122_3344_5566_7788);
        assert_eq!(s2.span_id, 1002);
        assert_eq!(s2.parent_id, 1001);
        assert_eq!(s2.service, "checkout");
        assert_eq!(s2.name, "db.query");
        assert_eq!(s2.meta.get("env").map(String::as_str), Some("staging"));
    }

    #[test]
    fn v1_decoder_skips_unknown_fields_without_desyncing_string_table() {
        let mut payload = Vec::new();
        mp_fixmap(&mut payload, 3);
        // Unknown key 99 introduces inline string "ghost" -> table id 1
        payload.push(99);
        mp_str(&mut payload, "ghost");
        // Env introduces "prod" -> table id 2
        payload.push(v1_keys::ENV_REF);
        mp_str(&mut payload, "prod");
        payload.push(v1_keys::CHUNKS);
        mp_fixarray(&mut payload, 1);

        mp_fixmap(&mut payload, 2);
        payload.push(v1_keys::CHUNK_TRACE_ID);
        mp_bin(&mut payload, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7]);
        payload.push(v1_keys::CHUNK_SPANS);
        mp_fixarray(&mut payload, 1);

        mp_fixmap(&mut payload, 3);
        payload.push(v1_keys::SPAN_SERVICE);
        payload.push(2); // must resolve to "prod", not "ghost"
        payload.push(v1_keys::SPAN_ID);
        payload.push(11);
        payload.push(v1_keys::SPAN_START);
        payload.push(100);

        let spans = decode_v1_traces(&payload).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].service, "prod");
        assert_eq!(spans[0].trace_id, 7);
        assert!(!spans[0].meta.contains_key("_dd.p.tid"));
    }

    #[test]
    fn v1_decoder_rejects_malformed_and_truncated_payloads() {
        // Missing chunks field
        let mut no_chunks = Vec::new();
        mp_fixmap(&mut no_chunks, 1);
        no_chunks.push(v1_keys::ENV_REF);
        mp_str(&mut no_chunks, "ci");
        assert!(decode_v1_traces(&no_chunks).is_err());

        // Truncated trace_id
        let truncated = vec![
            0x81,
            v1_keys::CHUNKS,
            0x91,
            0x81,
            v1_keys::CHUNK_TRACE_ID,
            0xc4,
            0x10,
            1,
            2,
            3,
        ];
        assert!(decode_v1_traces(&truncated).is_err());
    }

    #[test]
    fn gunzip_bounded_accepts_up_to_limit_and_rejects_oversized_payloads() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let compress = |raw: &[u8]| {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(raw).unwrap();
            encoder.finish().unwrap()
        };

        let exact = vec![b'a'; 1024];
        let exact_gz = compress(&exact);
        assert_eq!(gunzip_bounded(&exact_gz, 1024), Some(exact));

        let too_large = vec![b'b'; 1025];
        let too_large_gz = compress(&too_large);
        assert_eq!(gunzip_bounded(&too_large_gz, 1024), None);

        // Highly compressible payload exceeding MAX_BODY_BYTES (16 MiB) from a tiny gzip body.
        let bomb = vec![0u8; MAX_BODY_BYTES + 1024];
        let bomb_gz = compress(&bomb);
        assert!(
            bomb_gz.len() < 100 * 1024,
            "compressed gzip payload should stay tiny: {} bytes",
            bomb_gz.len()
        );
        assert_eq!(gunzip_bounded(&bomb_gz, MAX_BODY_BYTES), None);

        // End-to-end: ApmReceiver drops the oversized gzip request and remains healthy.
        let (tx, _rx) = mpsc::sync_channel(4);
        let mut receiver = ApmReceiver::start(tx).unwrap();
        let addr = receiver.addr;

        let mut stream = TcpStream::connect(addr).unwrap();
        let request = format!(
            "POST /v1.0/traces HTTP/1.1\r\nHost: localhost\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bomb_gz.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        stream.write_all(&bomb_gz).unwrap();
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        assert!(
            response.is_empty(),
            "oversized gzip request should be dropped: {response}"
        );

        // Follow-up /info request still succeeds.
        let mut health = TcpStream::connect(addr).unwrap();
        health
            .write_all(b"GET /info HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut health_resp = String::new();
        health.read_to_string(&mut health_resp).unwrap();
        receiver.stop();
        assert!(health_resp.starts_with("HTTP/1.1 200 OK"), "{health_resp}");
    }

    #[test]
    fn read_line_with_stop_preserves_partial_line_across_timeouts() {
        use std::collections::VecDeque;

        struct FragmentedReader {
            steps: VecDeque<std::io::Result<&'static [u8]>>,
        }

        impl Read for FragmentedReader {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                match self.steps.pop_front() {
                    Some(Ok(bytes)) => {
                        let n = bytes.len().min(out.len());
                        out[..n].copy_from_slice(&bytes[..n]);
                        Ok(n)
                    }
                    Some(Err(err)) => Err(err),
                    None => Ok(0),
                }
            }
        }

        let stop = AtomicBool::new(false);
        let mut reader = BufReader::new(FragmentedReader {
            steps: VecDeque::from([
                Ok(&b"POST /v1.0"[..]),
                Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout")),
                Ok(&b"/traces "[..]),
                Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "would block")),
                Ok(&b"HTTP/1.1\r\nHost: localhost\r\n"[..]),
            ]),
        });

        let mut line = String::from("stale content");
        let n = read_line_with_stop(&mut reader, &mut line, &stop);
        assert_eq!(line, "POST /v1.0/traces HTTP/1.1\r\n");
        assert_eq!(n, Some(line.len()));

        let n2 = read_line_with_stop(&mut reader, &mut line, &stop);
        assert_eq!(line, "Host: localhost\r\n");
        assert_eq!(n2, Some(line.len()));

        assert_eq!(read_line_with_stop(&mut reader, &mut line, &stop), None);
    }
}
