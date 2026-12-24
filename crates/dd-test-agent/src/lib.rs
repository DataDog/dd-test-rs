// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The agent process behind instrumented test binaries.
//!
//! The harness inside each test binary starts `dd-test-wrapper agent` and
//! streams test results to it over stdin. The agent owns configuration, CI
//! and git metadata, backend requests, event encoding and transport.

pub mod api;
pub mod ci;
mod codeowners;
pub mod config;
#[cfg(unix)]
pub mod daemon;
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
    let stdin = std::io::stdin();
    server::serve(stdin.lock(), std::io::stdout())
}

/// Runs the shared per-invocation agent daemon on a Unix domain socket.
#[cfg(unix)]
pub fn run_daemon(socket_path: &std::path::Path, parent_pid: u32) -> i32 {
    daemon::run(socket_path, parent_pid)
}
