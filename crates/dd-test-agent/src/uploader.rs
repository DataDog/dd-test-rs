// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Batches events and sends them from a background thread, so reading the
//! test binary's messages does not wait for each request.

use self::channel::{RecvTimeoutError, SyncSender};
use crate::event::Span;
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
/// Events waiting while a batch is sent. When uploads fall behind, `send`
/// waits instead of building a backlog, so finishing only sends what is left
/// within the test binary's finish timeout.
pub const MAX_QUEUED_EVENTS: usize = FLUSH_EVENTS;

pub struct Uploader {
    sender: Option<SyncSender<Span>>,
    thread: Option<JoinHandle<()>>,
}

impl Uploader {
    /// Calls `send` with a batch every `FLUSH_EVENTS` events, or `FLUSH_INTERVAL`
    /// after the first event of a batch, whichever comes first.
    pub fn start(send: impl FnMut(Vec<Span>) + Send + 'static) -> Uploader {
        Self::start_with_interval(FLUSH_INTERVAL, send)
    }

    pub(crate) fn start_with_interval(
        flush_interval: Duration,
        mut send: impl FnMut(Vec<Span>) + Send + 'static,
    ) -> Uploader {
        let (sender, events) = channel::sync_channel::<Span>(MAX_QUEUED_EVENTS);
        let thread = std::thread::Builder::new()
            .name("dd-test-uploader".into())
            .spawn(move || {
                let mut batch = Vec::new();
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
                            deadline.get_or_insert_with(|| channel::now(&events) + flush_interval);
                            batch.push(span);
                            if batch.len() < FLUSH_EVENTS {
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
                    send(std::mem::take(&mut batch));
                }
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
    use crate::event::Kind;
    use std::sync::mpsc;

    fn span() -> Span {
        Span::new(Kind::Test, "libtest.test", "s.t", "svc", 0)
    }

    #[test]
    fn flushes_partial_batches_on_time() {
        let (batches, received) = mpsc::channel();
        let mut uploader = Uploader::start(move |spans| {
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
        let mut uploader = Uploader::start_with_interval(Duration::from_secs(30), move |spans| {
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
        let mut uploader = Uploader::start(move |spans| {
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
}
