// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The agent process behind instrumented test binaries.
//!
//! The harness inside each test binary starts `dd-test-wrapper agent` and
//! streams test results to it over stdin. The agent owns configuration, CI
//! and git metadata, backend requests, event encoding and transport.

pub mod api;
pub mod ci;
pub mod config;
pub use dd_test_core::env;
pub mod event;
mod nextest;
pub mod read_cache;
pub use dd_test_core::ids;
pub mod server;
pub mod session;
pub mod telemetry;
pub mod transport;
pub mod uploader;

/// Runs the agent on the process's stdin and stdout.
pub fn run() -> i32 {
    close_inherited_fds();
    let stdin = std::io::stdin();
    server::serve(stdin.lock(), std::io::stdout())
}

/// Closes the descriptors this process inherited from the test binary. The agent
/// outlives it as the finalizer of a `cargo nextest run`, and nextest reports a
/// leak while a pipe of the run stays open.
#[cfg(unix)]
fn close_inherited_fds() {
    const FALLBACK_MAX_FD: libc::c_int = 65_536;
    for path in [c"/proc/self/fd", c"/dev/fd"] {
        let dir = unsafe { libc::opendir(path.as_ptr()) };
        if dir.is_null() {
            continue;
        }
        let dir_fd = unsafe { libc::dirfd(dir) };
        if dir_fd < 0 {
            unsafe { libc::closedir(dir) };
            continue;
        }
        let mut fds = Vec::new();
        loop {
            let entry = unsafe { libc::readdir(dir) };
            if entry.is_null() {
                break;
            }
            let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
            let fd = name.to_str().ok().and_then(|name| name.parse::<libc::c_int>().ok());
            fds.extend(fd.filter(|fd| *fd > 2 && *fd != dir_fd));
        }
        unsafe { libc::closedir(dir) };
        for fd in fds {
            unsafe { libc::close(fd) };
        }
        return;
    }
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let max_fd = match unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } {
        0 => limit.rlim_cur.max(limit.rlim_max).min(FALLBACK_MAX_FD as libc::rlim_t) as libc::c_int,
        _ => FALLBACK_MAX_FD,
    };
    for fd in 3..max_fd {
        unsafe { libc::close(fd) };
    }
}

#[cfg(not(unix))]
fn close_inherited_fds() {}
