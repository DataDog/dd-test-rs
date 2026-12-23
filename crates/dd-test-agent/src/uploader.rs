// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Batches events and sends them from a background thread, so reading the
//! test binary's messages does not wait for each request.

use crate::event::Span;
use dd_test_core::warn;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const FLUSH_EVENTS: usize = 500;
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(2);
/// Events waiting while a batch is sent. When uploads fall behind, `send`
/// waits instead of building a backlog, so finishing only sends what is left
/// within the test binary's finish timeout.
pub const MAX_QUEUED_EVENTS: usize = FLUSH_EVENTS;

pub struct Uploader {
    sender: Option<SyncSender<Span>>,
    thread: Option<JoinHandle<()>>,
    #[cfg(test)]
    on_full: Option<mpsc::Sender<()>>,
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
        let (sender, events) = mpsc::sync_channel::<Span>(MAX_QUEUED_EVENTS);
        let thread = std::thread::Builder::new()
            .name("dd-test-uploader".into())
            .spawn(move || {
                let mut batch = Vec::new();
                let mut deadline: Option<Instant> = None;
                loop {
                    let received = match deadline {
                        Some(deadline) => events.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                        None => events.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    };
                    match received {
                        Ok(span) => {
                            deadline.get_or_insert_with(|| Instant::now() + flush_interval);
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
            #[cfg(test)]
            on_full: None,
        }
    }

    pub fn send(&self, span: Span) {
        if let Some(sender) = &self.sender {
            #[cfg(test)]
            let span = if let Some(on_full) = &self.on_full {
                match sender.try_send(span) {
                    Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => return,
                    Err(mpsc::TrySendError::Full(span)) => {
                        let _ = on_full.send(());
                        span
                    }
                }
            } else {
                span
            };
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

    fn span() -> Span {
        Span::new(Kind::Test, "libtest.test", "s.t", "svc", 0)
    }

    #[test]
    fn flushes_partial_batches_on_time() {
        let (batches, received) = mpsc::channel();
        let mut uploader = Uploader::start_with_interval(Duration::from_millis(50), move |spans| {
            let _ = batches.send(spans.len());
        });

        uploader.send(span());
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

        // Fill the first batch and wait until the uploader thread is blocked inside `send`.
        for _ in 0..FLUSH_EVENTS {
            uploader.send(span());
        }
        assert_eq!(first_started_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

        // Check the queue capacity while the uploader is still waiting for the release.
        let sender = uploader.sender.as_ref().unwrap();
        for _ in 0..MAX_QUEUED_EVENTS {
            assert!(sender.try_send(span()).is_ok(), "the queue should have room");
        }
        let extra = match sender.try_send(span()) {
            Err(mpsc::TrySendError::Full(span)) => span,
            _ => panic!("the queue should be full"),
        };

        let (full_tx, full_rx) = mpsc::channel();
        uploader.on_full = Some(full_tx);
        let (unblocked_tx, unblocked_rx) = mpsc::channel();
        let sender_thread = std::thread::spawn(move || {
            uploader.send(extra);
            let _ = unblocked_tx.send(());
            uploader.close();
        });

        // Wait until `Uploader::send` observes the full queue, then confirm it
        // stays blocked while the callback is still gated.
        assert_eq!(full_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
        assert_eq!(
            unblocked_rx.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Timeout),
            "Uploader::send should block while the queue is full"
        );

        release_tx.send(()).unwrap();
        assert_eq!(unblocked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
        sender_thread.join().unwrap();

        let total: usize = batches_rx.try_iter().sum();
        assert_eq!(total, FLUSH_EVENTS + MAX_QUEUED_EVENTS + 1);
    }
}
