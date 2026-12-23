// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::any::Any;
use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::panic;
use std::rc::Rc;
use std::sync::Once;

pub struct PanicDetails {
    pub message: String,
    pub location: Option<String>,
    pub backtrace: Backtrace,
}

thread_local! {
    static CAPTURING: Cell<bool> = const { Cell::new(false) };
    static MAY_HAVE_DETAILS: Cell<bool> = const { Cell::new(false) };
    static LAST: RefCell<Option<PanicDetails>> = const { RefCell::new(None) };
}

/// Restores the previous panic capture state on this thread when dropped.
pub struct CaptureGuard {
    previous: bool,
    _thread_bound: PhantomData<Rc<()>>,
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        CAPTURING.with(|capturing| capturing.set(self.previous));
    }
}

/// Sets whether the panic hook captures panic details and backtraces on this
/// thread until the returned guard is dropped.
pub fn capture(enabled: bool) -> CaptureGuard {
    let previous = CAPTURING.with(|capturing| capturing.replace(enabled));
    CaptureGuard {
        previous,
        _thread_bound: PhantomData,
    }
}

/// Records the details of panics on threads actively capturing them, then runs the previous hook.
pub fn install_hook() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if CAPTURING.with(Cell::get) {
                let details = PanicDetails {
                    message: payload_message(info.payload()),
                    location: info
                        .location()
                        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())),
                    backtrace: Backtrace::force_capture(),
                };
                LAST.with(|last| *last.borrow_mut() = Some(details));
                MAY_HAVE_DETAILS.with(|pending| pending.set(true));
            } else if MAY_HAVE_DETAILS.with(|pending| pending.replace(false)) {
                let _ = LAST.try_with(|last| *last.borrow_mut() = None);
            }
            previous(info);
        }));
    });
}

pub fn clear() {
    if MAY_HAVE_DETAILS.with(|pending| pending.replace(false)) {
        LAST.with(|last| *last.borrow_mut() = None);
    }
}

pub fn take() -> Option<PanicDetails> {
    if MAY_HAVE_DETAILS.with(|pending| pending.replace(false)) {
        LAST.with(|last| last.borrow_mut().take())
    } else {
        None
    }
}

pub fn payload_message(payload: &(dyn Any + Send)) -> String {
    payload_str(payload)
        .map(str::to_string)
        .unwrap_or_else(|| "Box<dyn Any>".to_string())
}

pub fn payload_str(payload: &(dyn Any + Send)) -> Option<&str> {
    payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&'static str>().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_only_while_guard_is_enabled_on_this_thread() {
        install_hook();

        clear();
        let _ = panic::catch_unwind(|| panic!("outside"));
        assert!(take().is_none(), "panics outside a capture guard are not recorded");

        {
            let _guard = capture(true);
            let _ = panic::catch_unwind(|| panic!("inside"));
            let details = take().expect("panic inside enabled guard is recorded");
            assert_eq!(details.message, "inside");
            assert!(details.location.is_some());

            // A nested disabled guard suppresses capture and restores it on drop.
            {
                let _disabled = capture(false);
                let _ = panic::catch_unwind(|| panic!("suppressed"));
                assert!(take().is_none(), "panics inside disabled guard are not recorded");
            }

            let _ = panic::catch_unwind(|| panic!("restored"));
            assert_eq!(take().expect("capture restored after inner guard").message, "restored");

            // Other threads do not inherit this thread's capture flag.
            let child_captured = std::thread::spawn(|| {
                let _ = panic::catch_unwind(|| panic!("other thread"));
                take().is_some()
            })
            .join()
            .unwrap();
            assert!(!child_captured, "panics on non-capturing threads are not recorded");
        }

        let _ = panic::catch_unwind(|| panic!("after drop"));
        assert!(take().is_none(), "capture stops after the guard is dropped");
    }

    #[test]
    fn capture_guard_is_not_send() {
        struct Wrapper<T>(PhantomData<T>);
        trait NotSend {
            fn is_send() -> bool {
                false
            }
        }
        impl<T> NotSend for Wrapper<T> {}
        impl<T: Send> Wrapper<T> {
            fn is_send() -> bool {
                true
            }
        }
        assert!(Wrapper::<bool>::is_send());
        assert!(!Wrapper::<CaptureGuard>::is_send());
    }

    #[test]
    fn uncaptured_panic_discards_stale_details() {
        install_hook();
        clear();

        {
            let _guard = capture(true);
            let _ = panic::catch_unwind(|| panic!("same message"));
        }

        let _ = panic::catch_unwind(|| panic!("same message"));
        assert!(
            take().is_none(),
            "uncaptured panic must discard stale details from an earlier captured panic"
        );
    }
}
