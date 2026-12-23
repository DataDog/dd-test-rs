// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Thread-local active test span context and process-wide flush hooks.
//!
//! `dd-test-harness` enters a [`ContextGuard`] around every test execution and
//! exports three versioned C-ABI symbols (`dd_test_rs_harness_v1_current_context`,
//! `dd_test_rs_harness_v1_register_flush`, and `dd_test_rs_harness_v1_trace_agent_url`)
//! so an in-process APM tracer such as `datadog-opentelemetry` can correlate its
//! spans with the running test and flush buffered spans before the test binary
//! exits, without any compile-time coupling between crates.

use std::cell::Cell;
use std::sync::{Mutex, OnceLock};

/// C-ABI version expected by the `dd_test_rs_harness_v1_*` symbols.
pub const ABI_VERSION: u32 = 1;

/// Maximum number of distinct flush callbacks accepted per process.
const MAX_FLUSH_HOOKS: usize = 32;

/// Callback signature accepted by [`register_flush`] and `dd_test_rs_harness_v1_register_flush`.
///
/// Uses `extern "C-unwind"` so Rust callbacks that unwind can be caught and isolated
/// by [`flush_all`] instead of aborting the test binary. ABI-compatible with
/// non-panicking `extern "C" fn()` callbacks.
pub type FlushCallback = extern "C-unwind" fn();

thread_local! {
    static CURRENT: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
}

struct FlushRegistry {
    hooks: Mutex<Vec<FlushCallback>>,
}

impl FlushRegistry {
    const fn new() -> Self {
        Self {
            hooks: Mutex::new(Vec::new()),
        }
    }

    fn register(&self, callback: FlushCallback) -> bool {
        let mut hooks = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
        let addr = callback as *const () as usize;
        if hooks.iter().any(|existing| (*existing as *const () as usize) == addr) {
            return true;
        }
        if hooks.len() >= MAX_FLUSH_HOOKS {
            return false;
        }
        hooks.push(callback);
        true
    }

    fn flush_all(&self) {
        let hooks: Vec<FlushCallback> = self.hooks.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for hook in hooks {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook()));
        }
    }
}

static FLUSH_HOOKS: FlushRegistry = FlushRegistry::new();
static TRACE_AGENT_URL: OnceLock<String> = OnceLock::new();

/// Records the local APM trace receiver URL served by `dd-test-agent` without
/// mutating process environment variables (which would be unsound after threads spawn).
pub fn set_trace_agent_url(url: String) {
    let _ = TRACE_AGENT_URL.set(url);
}

/// Returns the local APM trace receiver URL if the agent started one.
pub fn trace_agent_url() -> Option<&'static str> {
    TRACE_AGENT_URL.get().map(String::as_str)
}

/// RAII guard that binds `(trace_id, span_id)` on the current thread until dropped.
pub struct ContextGuard {
    previous: Option<(u64, u64)>,
}

impl ContextGuard {
    pub fn enter(trace_id: u64, span_id: u64) -> ContextGuard {
        let previous = CURRENT.with(|slot| slot.replace(Some((trace_id, span_id))));
        ContextGuard { previous }
    }
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        CURRENT.with(|slot| slot.set(self.previous));
    }
}

/// Returns the `(trace_id, span_id)` of the test currently executing on this thread, if any.
pub fn current() -> Option<(u64, u64)> {
    CURRENT.with(Cell::get)
}

/// Registers a flush callback invoked before the test session (or retry worker) finishes.
/// Duplicate callbacks are ignored and still return `true`.
pub fn register_flush(callback: FlushCallback) -> bool {
    FLUSH_HOOKS.register(callback)
}

/// Invokes all registered flush callbacks, isolating panics so test reporting still finishes.
pub fn flush_all() {
    FLUSH_HOOKS.flush_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn context_guard_sets_and_restores_on_drop_and_unwind() {
        assert_eq!(current(), None);
        {
            let _outer = ContextGuard::enter(11, 22);
            assert_eq!(current(), Some((11, 22)));
            let panicked = std::panic::catch_unwind(|| {
                let _inner = ContextGuard::enter(33, 44);
                assert_eq!(current(), Some((33, 44)));
                panic!("boom");
            });
            assert!(panicked.is_err());
            assert_eq!(current(), Some((11, 22)));
        }
        assert_eq!(current(), None);
    }

    #[test]
    fn context_is_thread_local() {
        let _guard = ContextGuard::enter(101, 202);
        let other = std::thread::spawn(|| {
            assert_eq!(current(), None);
            let _inner = ContextGuard::enter(303, 404);
            current()
        })
        .join()
        .unwrap();
        assert_eq!(other, Some((303, 404)));
        assert_eq!(current(), Some((101, 202)));
    }

    static FLUSH_CALLS: AtomicUsize = AtomicUsize::new(0);
    static AFTER_PANIC_CALLS: AtomicUsize = AtomicUsize::new(0);

    extern "C-unwind" fn test_flush() {
        FLUSH_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    extern "C-unwind" fn panicking_flush() {
        panic!("flush callback panic");
    }

    extern "C-unwind" fn after_panic_flush() {
        AFTER_PANIC_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn flush_hooks_deduplicate_and_run() {
        let registry = FlushRegistry::new();
        FLUSH_CALLS.store(0, Ordering::SeqCst);
        assert!(registry.register(test_flush));
        assert!(registry.register(test_flush));
        registry.flush_all();
        assert_eq!(FLUSH_CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn flush_all_isolates_panicking_callback_and_runs_subsequent_callbacks() {
        let registry = FlushRegistry::new();
        AFTER_PANIC_CALLS.store(0, Ordering::SeqCst);
        assert!(registry.register(panicking_flush));
        assert!(registry.register(after_panic_flush));
        registry.flush_all();
        assert_eq!(AFTER_PANIC_CALLS.load(Ordering::SeqCst), 1);
    }
}
