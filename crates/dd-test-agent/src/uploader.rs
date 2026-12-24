// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Batches events and sends them from a background thread, so reading the
//! test binary's messages does not wait for each request.

use self::channel::{RecvTimeoutError, SyncSender};
use crate::event::{encoded_event_size, encoded_payload_overhead, Metadata, Span};
use dd_test_core::warn;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(not(test))]
mod channel {
    use std::sync::mpsc::Receiver;
    pub use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
    use std::time::Instant;

    #[inline]
    pub fn now<T>(_: &Receiver<T>) -> Instant {
        Instant::now()
    }
}

#[cfg(test)]
mod channel {
    use std::collections::VecDeque;
    pub use std::sync::mpsc::RecvTimeoutError;
    use std::sync::mpsc::{self, SendError, TrySendError};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    struct State<T> {
        queue: VecDeque<T>,
        capacity: usize,
        sender_closed: bool,
        receiver_closed: bool,
        blocked_senders: usize,
        manual_timeouts: bool,
        manual_now: Option<Instant>,
        pending_timeout: Option<Duration>,
        timeout_fired: bool,
    }

    struct Inner<T> {
        state: Mutex<State<T>>,
        not_empty: Condvar,
        not_full: Condvar,
        sender_blocked: Condvar,
        timeout_waiting: Condvar,
    }

    pub struct SyncSender<T>(Arc<Inner<T>>);
    pub struct Receiver<T>(Arc<Inner<T>>);
    pub struct BlockProbe<T>(Arc<Inner<T>>);
    pub struct TimeoutController<T>(Arc<Inner<T>>);

    pub fn sync_channel<T>(capacity: usize) -> (SyncSender<T>, Receiver<T>) {
        assert!(capacity > 0, "the test channel requires positive capacity");
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                queue: VecDeque::with_capacity(capacity),
                capacity,
                sender_closed: false,
                receiver_closed: false,
                blocked_senders: 0,
                manual_timeouts: false,
                manual_now: None,
                pending_timeout: None,
                timeout_fired: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            sender_blocked: Condvar::new(),
            timeout_waiting: Condvar::new(),
        });
        (SyncSender(Arc::clone(&inner)), Receiver(inner))
    }

    impl<T> SyncSender<T> {
        pub fn send(&self, value: T) -> Result<(), SendError<T>> {
            let mut state = self.0.state.lock().unwrap();
            while state.queue.len() >= state.capacity && !state.receiver_closed {
                state.blocked_senders += 1;
                self.0.sender_blocked.notify_all();
                state = self.0.not_full.wait(state).unwrap();
                state.blocked_senders -= 1;
            }
            if state.receiver_closed {
                return Err(SendError(value));
            }
            state.queue.push_back(value);
            self.0.not_empty.notify_one();
            Ok(())
        }

        pub fn try_send(&self, value: T) -> Result<(), TrySendError<T>> {
            let mut state = self.0.state.lock().unwrap();
            if state.receiver_closed {
                return Err(TrySendError::Disconnected(value));
            }
            if state.queue.len() >= state.capacity {
                return Err(TrySendError::Full(value));
            }
            state.queue.push_back(value);
            self.0.not_empty.notify_one();
            Ok(())
        }

        pub fn block_probe(&self) -> BlockProbe<T> {
            BlockProbe(Arc::clone(&self.0))
        }

        pub fn control_timeouts(&self) -> TimeoutController<T> {
            let mut state = self.0.state.lock().unwrap();
            state.manual_timeouts = true;
            state.manual_now = Some(Instant::now());
            TimeoutController(Arc::clone(&self.0))
        }
    }

    pub fn now<T>(receiver: &Receiver<T>) -> Instant {
        receiver.0.state.lock().unwrap().manual_now.unwrap_or_else(Instant::now)
    }

    impl<T> Drop for SyncSender<T> {
        fn drop(&mut self) {
            let mut state = self.0.state.lock().unwrap();
            state.sender_closed = true;
            self.0.not_empty.notify_all();
            self.0.sender_blocked.notify_all();
            self.0.timeout_waiting.notify_all();
        }
    }

    impl<T> Receiver<T> {
        pub fn recv(&self) -> Result<T, mpsc::RecvError> {
            let mut state = self.0.state.lock().unwrap();
            loop {
                if let Some(value) = state.queue.pop_front() {
                    self.0.not_full.notify_one();
                    return Ok(value);
                }
                if state.sender_closed {
                    return Err(mpsc::RecvError);
                }
                state = self.0.not_empty.wait(state).unwrap();
            }
        }

        pub fn recv_timeout(&self, timeout: Duration) -> Result<T, RecvTimeoutError> {
            let deadline = Instant::now() + timeout;
            let mut state = self.0.state.lock().unwrap();
            loop {
                if let Some(value) = state.queue.pop_front() {
                    self.0.not_full.notify_one();
                    return Ok(value);
                }
                if state.sender_closed {
                    return Err(RecvTimeoutError::Disconnected);
                }
                if state.manual_timeouts {
                    if timeout.is_zero() {
                        return Err(RecvTimeoutError::Timeout);
                    }
                    if state.timeout_fired {
                        state.timeout_fired = false;
                        return Err(RecvTimeoutError::Timeout);
                    }
                    state.pending_timeout = Some(timeout);
                    self.0.timeout_waiting.notify_all();
                    state = self.0.not_empty.wait(state).unwrap();
                    state.pending_timeout = None;
                    continue;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(RecvTimeoutError::Timeout);
                }
                let (next, wait) = self.0.not_empty.wait_timeout(state, remaining).unwrap();
                state = next;
                if wait.timed_out() && state.queue.is_empty() && !state.sender_closed {
                    return Err(RecvTimeoutError::Timeout);
                }
            }
        }
    }

    impl<T> Drop for Receiver<T> {
        fn drop(&mut self) {
            let mut state = self.0.state.lock().unwrap();
            state.receiver_closed = true;
            self.0.not_full.notify_all();
            self.0.sender_blocked.notify_all();
            self.0.timeout_waiting.notify_all();
        }
    }

    impl<T> BlockProbe<T> {
        pub fn wait_until_blocked(&self, timeout: Duration) -> bool {
            let state = self.0.state.lock().unwrap();
            let (state, _) = self
                .0
                .sender_blocked
                .wait_timeout_while(state, timeout, |state| {
                    state.blocked_senders == 0 && !state.sender_closed && !state.receiver_closed
                })
                .unwrap();
            state.blocked_senders > 0
        }
    }

    impl<T> TimeoutController<T> {
        pub fn wait_for_timeout(&self, timeout: Duration) -> Option<Duration> {
            let state = self.0.state.lock().unwrap();
            let (state, _) = self
                .0
                .timeout_waiting
                .wait_timeout_while(state, timeout, |state| {
                    state.pending_timeout.is_none() && !state.sender_closed && !state.receiver_closed
                })
                .unwrap();
            state.pending_timeout
        }

        pub fn fire_timeout(&self) {
            let mut state = self.0.state.lock().unwrap();
            state.timeout_fired = true;
            self.0.not_empty.notify_one();
        }
    }
}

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
        Self::start_with(metadata, MAX_PAYLOAD, FLUSH_INTERVAL, send)
    }

    #[cfg(test)]
    fn start_with_limit(
        metadata: Metadata,
        max_payload: usize,
        send: impl FnMut(Vec<Span>) + Send + 'static,
    ) -> Uploader {
        Self::start_with(metadata, max_payload, FLUSH_INTERVAL, send)
    }

    #[cfg(test)]
    fn start_with_interval(
        metadata: Metadata,
        flush_interval: Duration,
        send: impl FnMut(Vec<Span>) + Send + 'static,
    ) -> Uploader {
        Self::start_with(metadata, MAX_PAYLOAD, flush_interval, send)
    }

    fn start_with(
        metadata: Metadata,
        max_payload: usize,
        flush_interval: Duration,
        mut send: impl FnMut(Vec<Span>) + Send + 'static,
    ) -> Uploader {
        let overhead = encoded_payload_overhead(&metadata);
        let (sender, events) = channel::sync_channel::<Span>(MAX_QUEUED_EVENTS);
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
                            Some(deadline) => {
                                events.recv_timeout(deadline.saturating_duration_since(channel::now(&events)))
                            }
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
                                deadline.get_or_insert_with(|| channel::now(&events) + flush_interval);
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
    use std::sync::mpsc;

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
    fn flushes_partial_batches_on_time() {
        let (batches, received) = mpsc::channel();
        let mut uploader = Uploader::start(metadata(), move |spans| {
            let _ = batches.send(spans.len());
        });
        let timeouts = uploader.sender.as_ref().unwrap().control_timeouts();

        uploader.send(span());
        let requested = timeouts
            .wait_for_timeout(Duration::from_secs(5))
            .expect("uploader should wait for the partial-batch deadline");
        assert_eq!(requested, FLUSH_INTERVAL);
        assert_eq!(
            received.try_recv(),
            Err(mpsc::TryRecvError::Empty),
            "partial batch should not flush before its deadline expires"
        );

        timeouts.fire_timeout();
        assert_eq!(received.recv_timeout(Duration::from_secs(5)), Ok(1));
        uploader.close();
    }

    #[test]
    fn sends_full_batches_and_flushes_on_close() {
        let (batches, received) = mpsc::channel();
        let mut uploader = Uploader::start_with_interval(metadata(), Duration::from_secs(30), move |spans| {
            let _ = batches.send(spans.len());
        });
        for _ in 0..FLUSH_EVENTS {
            uploader.send(span());
        }
        assert_eq!(received.recv_timeout(Duration::from_secs(5)), Ok(FLUSH_EVENTS));

        uploader.send(span());
        uploader.send(span());
        uploader.close();
        assert_eq!(received.try_recv(), Ok(2));
    }

    #[test]
    fn a_slow_send_only_blocks_new_events_once_the_queue_is_full() {
        let (first_started_tx, first_started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (batches_tx, batches_rx) = mpsc::channel();
        let mut first_started = Some(first_started_tx);
        let mut uploader = Uploader::start(metadata(), move |spans| {
            if let Some(started) = first_started.take() {
                let _ = started.send(());
                let _ = release_rx.recv();
            }
            let _ = batches_tx.send(spans.len());
        });
        let timeouts = uploader.sender.as_ref().unwrap().control_timeouts();

        // Flush one span and wait for the callback with the queue empty.
        uploader.send(span());
        assert!(
            timeouts.wait_for_timeout(Duration::from_secs(5)).is_some(),
            "uploader should wait for the setup span's flush deadline"
        );
        timeouts.fire_timeout();
        assert_eq!(first_started_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

        // Fill the queue through `Uploader::send` while the callback is gated,
        // confirm it completes without blocking, then verify the next send blocks.
        let probe = uploader.sender.as_ref().unwrap().block_probe();
        let (filled_tx, filled_rx) = mpsc::channel();
        let (unblocked_tx, unblocked_rx) = mpsc::channel();
        let sender_thread = std::thread::spawn(move || {
            for _ in 0..MAX_QUEUED_EVENTS {
                uploader.send(span());
            }
            let sender = uploader.sender.as_ref().unwrap();
            let extra = match sender.try_send(span()) {
                Err(mpsc::TrySendError::Full(span)) => span,
                _ => panic!("the queue should be full"),
            };
            let _ = filled_tx.send(());

            uploader.send(extra);
            let _ = unblocked_tx.send(());
            uploader.close();
        });
        assert_eq!(
            filled_rx.recv_timeout(Duration::from_secs(5)),
            Ok(()),
            "Uploader::send should fill the queue while the callback is gated"
        );

        // Wait until `Uploader::send` is actually parked inside the full-queue
        // enqueue call, and confirm it has not returned before releasing the uploader.
        assert!(
            probe.wait_until_blocked(Duration::from_secs(5)),
            "Uploader::send should block while the queue is full"
        );
        assert_eq!(
            unblocked_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty),
            "Uploader::send should remain blocked while the callback is gated"
        );

        release_tx.send(()).unwrap();
        assert_eq!(unblocked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
        sender_thread.join().unwrap();

        let total: usize = batches_rx.try_iter().sum();
        assert_eq!(total, MAX_QUEUED_EVENTS + 2);
    }

    #[test]
    #[should_panic(expected = "the test channel requires positive capacity")]
    fn test_channel_rejects_zero_capacity() {
        let _ = channel::sync_channel::<()>(0);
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
