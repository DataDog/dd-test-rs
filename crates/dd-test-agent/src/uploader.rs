// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Batches events and sends them from a background thread, so reading the
//! test binary's messages does not wait for each request.

use crate::event::{encoded_event_size, encoded_payload_overhead, Metadata, Span};
use dd_test_core::warn;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const FLUSH_EVENTS: usize = 500;
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(2);
/// The largest payload the intake accepts, uncompressed.
pub const MAX_PAYLOAD: usize = 5_100_000;
/// Events waiting while a batch is sent. When uploads fall behind, `send`
/// waits instead of building a backlog, so finishing only sends what is left
/// within the test binary's finish timeout.
pub const MAX_QUEUED_EVENTS: usize = FLUSH_EVENTS;

/// Additional MessagePack array header bytes beyond the 1-byte empty `fixarray`
/// already included in `encoded_payload_overhead`.
fn array_header_extra(event_count: usize) -> usize {
    match event_count {
        0..=15 => 0,
        16..=65_535 => 2,
        _ => 4,
    }
}

fn batch_payload_size(overhead: usize, event_count: usize, event_bytes: usize) -> usize {
    overhead
        .saturating_add(array_header_extra(event_count))
        .saturating_add(event_bytes)
}

fn batch_full(overhead: usize, count: usize, event_bytes: usize, next_event_size: usize, max_payload: usize) -> bool {
    count > 0
        && (count == FLUSH_EVENTS
            || batch_payload_size(overhead, count + 1, event_bytes.saturating_add(next_event_size)) > max_payload)
}

/// Splits `spans` into batches of at most `FLUSH_EVENTS` events and
/// `MAX_PAYLOAD` uncompressed bytes.
pub fn batches<'a>(metadata: &Metadata, spans: &'a [Span]) -> Vec<&'a [Span]> {
    batches_within(metadata, spans, MAX_PAYLOAD)
}

/// Splits `spans` into batches of at most `FLUSH_EVENTS` events and
/// `max_payload` uncompressed bytes.
pub fn batches_within<'a>(metadata: &Metadata, spans: &'a [Span], max_payload: usize) -> Vec<&'a [Span]> {
    let overhead = encoded_payload_overhead(metadata);
    let mut batches = Vec::new();
    let mut start = 0;
    let mut event_bytes = 0;
    for (index, span) in spans.iter().enumerate() {
        let size = encoded_event_size(span);
        if batch_full(overhead, index - start, event_bytes, size, max_payload) {
            batches.push(&spans[start..index]);
            start = index;
            event_bytes = 0;
        }
        event_bytes = event_bytes.saturating_add(size);
    }
    if start < spans.len() {
        batches.push(&spans[start..]);
    }
    batches
}

pub struct Uploader {
    sender: Option<SyncSender<Span>>,
    thread: Option<JoinHandle<()>>,
}

impl Uploader {
    /// Calls `send` with a batch every `FLUSH_EVENTS` events, `MAX_PAYLOAD`
    /// uncompressed bytes, or `FLUSH_INTERVAL` after the first event of a
    /// batch, whichever comes first.
    pub fn start(metadata: Metadata, send: impl FnMut(Vec<Span>) + Send + 'static) -> Uploader {
        Self::start_with_limit(metadata, MAX_PAYLOAD, send)
    }

    fn start_with_limit(
        metadata: Metadata,
        max_payload: usize,
        mut send: impl FnMut(Vec<Span>) + Send + 'static,
    ) -> Uploader {
        let overhead = encoded_payload_overhead(&metadata);
        let (sender, events) = mpsc::sync_channel::<Span>(MAX_QUEUED_EVENTS);
        let warn_sink = dd_test_core::log::current_warn_sink();
        let thread = std::thread::Builder::new()
            .name("dd-test-uploader".into())
            .spawn(move || {
                dd_test_core::log::with_warn_sink(warn_sink, || {
                    let mut batch = Vec::new();
                    let mut event_bytes = 0;
                    let mut deadline: Option<Instant> = None;
                    loop {
                        let received = match deadline {
                            Some(deadline) => events.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                            None => events.recv().map_err(|_| RecvTimeoutError::Disconnected),
                        };
                        match received {
                            Ok(span) => {
                                let size = encoded_event_size(&span);
                                if batch_full(overhead, batch.len(), event_bytes, size, max_payload) {
                                    send(std::mem::take(&mut batch));
                                    event_bytes = 0;
                                    deadline = None;
                                }
                                deadline.get_or_insert_with(|| Instant::now() + FLUSH_INTERVAL);
                                batch.push(span);
                                event_bytes = event_bytes.saturating_add(size);
                                if batch.len() < FLUSH_EVENTS
                                    && batch_payload_size(overhead, batch.len(), event_bytes) < max_payload
                                {
                                    continue;
                                }
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => {
                                if !batch.is_empty() {
                                    send(batch);
                                }
                                return;
                            }
                        }
                        deadline = None;
                        event_bytes = 0;
                        send(std::mem::take(&mut batch));
                    }
                });
            });
        let thread = match thread {
            Ok(thread) => Some(thread),
            Err(error) => {
                warn!("test results will not be sent to Datadog: {error}");
                None
            }
        };
        Uploader {
            sender: Some(sender),
            thread,
        }
    }

    pub fn send(&self, span: Span) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(span);
        }
    }

    /// Sends the last batch and waits until every event is handled.
    pub fn close(&mut self) {
        drop(self.sender.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{encode_payload, Kind};

    fn metadata() -> Metadata {
        Metadata {
            runtime_id: "r".into(),
            library_version: "0".into(),
            env: "ci".into(),
            session_name: "unit".into(),
        }
    }

    fn span() -> Span {
        Span::new(Kind::Test, "libtest.test", "s.t", "svc", 0)
    }

    #[test]
    fn sends_full_batches_on_time_and_on_close() {
        let (batches, received) = mpsc::channel();
        let mut uploader = Uploader::start(metadata(), move |spans| {
            let _ = batches.send(spans.len());
        });
        for _ in 0..FLUSH_EVENTS {
            uploader.send(span());
        }
        assert_eq!(received.recv_timeout(Duration::from_secs(1)), Ok(FLUSH_EVENTS));

        uploader.send(span());
        let started = Instant::now();
        assert_eq!(received.recv_timeout(FLUSH_INTERVAL * 2), Ok(1));
        assert!(started.elapsed() >= FLUSH_INTERVAL - Duration::from_millis(100));

        uploader.send(span());
        uploader.send(span());
        uploader.close();
        assert_eq!(received.try_recv(), Ok(2));
    }

    #[test]
    fn a_slow_send_only_blocks_new_events_once_the_queue_is_full() {
        let mut uploader = Uploader::start(metadata(), |_| std::thread::sleep(Duration::from_millis(500)));
        let started = Instant::now();
        for _ in 0..FLUSH_EVENTS + MAX_QUEUED_EVENTS {
            uploader.send(span());
        }
        assert!(started.elapsed() < Duration::from_millis(200));
        for _ in 0..FLUSH_EVENTS {
            uploader.send(span());
        }
        assert!(started.elapsed() >= Duration::from_millis(400));
        uploader.close();
    }

    #[test]
    fn splits_batches_when_payload_bytes_exceed_limit_including_oversized_single_event() {
        let meta = metadata();
        let (tx, rx) = mpsc::channel();
        let limit = 4_000;
        let mut uploader = Uploader::start_with_limit(meta.clone(), limit, move |spans| {
            let _ = tx.send(spans);
        });

        let make_span = |tag_len: usize, name: &str| {
            let mut s = Span::new(Kind::Test, "libtest.test", name, "svc", 0);
            s.set("filler", "x".repeat(tag_len));
            s
        };

        // Five 1,500-byte spans should split into multiple batches each <= limit.
        for i in 0..5 {
            uploader.send(make_span(1_500, &format!("s.t{i}")));
        }
        // Single span larger than `limit` flushes cleanly in its own 1-event batch without looping.
        uploader.send(make_span(4_500, "s.huge"));
        // Trailing normal span after the oversized one is still delivered.
        uploader.send(make_span(1_000, "s.after"));
        uploader.close();

        let received: Vec<Vec<Span>> = rx.try_iter().collect();
        let total: usize = received.iter().map(Vec::len).sum();
        assert_eq!(total, 7);
        assert!(received.len() >= 4);

        let huge_batch = received
            .iter()
            .find(|b| b.iter().any(|s| s.resource == "s.huge"))
            .expect("oversized span must be sent");
        assert_eq!(huge_batch.len(), 1);

        for batch in &received {
            if batch.len() > 1 || batch[0].resource != "s.huge" {
                assert!(
                    encode_payload(&meta, batch).len() <= limit,
                    "batch exceeded payload limit"
                );
            }
        }
    }

    #[test]
    fn splits_batches_at_real_max_payload_limit() {
        let meta = metadata();
        let (tx, rx) = mpsc::channel();
        let mut uploader = Uploader::start(meta.clone(), move |spans| {
            let _ = tx.send(spans);
        });

        // Build spans with 200 tags of 4,000 bytes each (~800 KB encoded per span);
        // 8 spans (~6.4 MB) must split into >= 2 payloads each <= MAX_PAYLOAD.
        for i in 0..8 {
            let mut s = Span::new(Kind::Test, "libtest.test", &format!("s.big{i}"), "svc", 0);
            for t in 0..200 {
                s.set(&format!("k{t:03}"), "v".repeat(4_000));
            }
            uploader.send(s);
        }
        uploader.close();

        let received: Vec<Vec<Span>> = rx.try_iter().collect();
        assert_eq!(received.iter().map(Vec::len).sum::<usize>(), 8);
        assert!(received.len() >= 2, "expected split across MAX_PAYLOAD");
        assert!(received
            .iter()
            .all(|batch| encode_payload(&meta, batch).len() <= MAX_PAYLOAD));
    }

    #[test]
    fn counts_shared_metadata_once_per_batch_and_matches_encoded_size() {
        let meta = Metadata {
            runtime_id: "r".into(),
            library_version: "0".into(),
            env: "ci".into(),
            // 5,000 three-byte UTF-8 characters (15,000 bytes, repeated across metadata sections = ~60 KB).
            session_name: "中".repeat(5_000),
        };
        let overhead = encoded_payload_overhead(&meta);
        assert!(overhead > 60_000);

        // Exact size check across fixarray (0, 1, 15) and array16 (16, 500) header sizes.
        let small_spans: Vec<Span> = (0..FLUSH_EVENTS)
            .map(|i| Span::new(Kind::Test, "libtest.test", &format!("s.t{i}"), "svc", 0))
            .collect();
        for count in [0, 1, 15, 16, FLUSH_EVENTS] {
            let slice = &small_spans[..count];
            let event_bytes: usize = slice.iter().map(encoded_event_size).sum();
            assert_eq!(
                batch_payload_size(overhead, count, event_bytes),
                encode_payload(&meta, slice).len(),
                "exact size mismatch for {count} events"
            );
        }

        // 500 small events with ~60 KB shared metadata fit in a single upload batch (< 5.1 MB).
        let (tx, rx) = mpsc::channel();
        let mut uploader = Uploader::start(meta.clone(), move |spans| {
            let _ = tx.send(spans);
        });
        for s in &small_spans {
            uploader.send(s.clone());
        }
        uploader.close();

        let uploaded: Vec<Vec<Span>> = rx.try_iter().collect();
        assert_eq!(uploaded.len(), 1);
        assert_eq!(uploaded[0].len(), FLUSH_EVENTS);
        assert!(encode_payload(&meta, &uploaded[0]).len() <= MAX_PAYLOAD);

        // `batches` also keeps all 500 small events in a single batch.
        let split = batches(&meta, &small_spans);
        assert_eq!(split.len(), 1);
        assert_eq!(split[0].len(), FLUSH_EVENTS);

        // When accumulated event bytes + shared metadata exceed the limit, batches still split accurately.
        let limit = overhead + 20 * encoded_event_size(&small_spans[0]);
        let (tx, rx) = mpsc::channel();
        let mut limited = Uploader::start_with_limit(meta.clone(), limit, move |spans| {
            let _ = tx.send(spans);
        });
        for s in &small_spans[..50] {
            limited.send(s.clone());
        }
        limited.close();

        let limited_batches: Vec<Vec<Span>> = rx.try_iter().collect();
        assert_eq!(limited_batches.iter().map(Vec::len).sum::<usize>(), 50);
        assert_eq!(limited_batches.len(), 3);
        assert!(limited_batches
            .iter()
            .all(|batch| encode_payload(&meta, batch).len() <= limit));
    }
}
