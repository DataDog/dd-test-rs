// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Per-invocation Unix domain socket daemon that shares `Transport`,
//! `Telemetry`, and repository/CODEOWNERS discovery across the test binaries of
//! one `cargo test` run.

#![cfg(unix)]

use crate::config::Config;
use crate::session::{AgentSession, SharedState};
use dd_test_core::protocol::Message;
use dd_test_core::{debug, warn};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const POLL_INTERVAL_MS: libc::c_int = 20;
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const POST_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(120);

/// Runs the shared agent daemon on `socket_path`, exiting promptly once
/// `parent_pid` exits or after an idle timeout with no active connections.
pub fn run(socket_path: &Path, parent_pid: u32) -> i32 {
    // Detach from the spawning test binary's process group so signals aimed at
    // one test binary do not kill the shared daemon mid-upload.
    unsafe {
        libc::setsid();
    }
    let config = Config::from_env();
    dd_test_core::log::set_debug(config.debug);
    serve_socket(socket_path, parent_pid, config, DEFAULT_IDLE_TIMEOUT)
}

pub(crate) fn serve_socket(socket_path: &Path, parent_pid: u32, config: Config, idle_timeout: Duration) -> i32 {
    if let Some(parent) = socket_path.parent() {
        if let Err(error) = ensure_private_socket_dir(parent) {
            warn!("{error}");
            return 1;
        }
    }

    let lock_path = lock_file_path(socket_path);
    let Some(_lock) = try_acquire_lock(&lock_path) else {
        // Another racing daemon already owns this socket.
        return 0;
    };

    let _ = std::fs::remove_file(socket_path);
    let listener = match UnixListener::bind(socket_path) {
        Ok(listener) => listener,
        Err(error) => {
            warn!("could not bind daemon socket {}: {error}", socket_path.display());
            let _ = std::fs::remove_file(&lock_path);
            return 1;
        }
    };
    let _ = std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600));
    if let Err(error) = listener.set_nonblocking(true) {
        warn!("could not configure daemon socket: {error}");
        let _ = std::fs::remove_file(socket_path);
        let _ = std::fs::remove_file(&lock_path);
        return 1;
    }

    let parent = ParentWatch::new(parent_pid);
    let shared = Arc::new(SharedState::new(config, Some(parent_pid)));
    let active = Arc::new(AtomicUsize::new(0));
    let mut idle_since: Option<Instant> = Some(Instant::now());
    let mut parent_exited_at: Option<Instant> = None;

    loop {
        let mut pfd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, POLL_INTERVAL_MS) };
        if ready > 0 && (pfd.revents & libc::POLLIN) != 0 {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stream.set_nonblocking(false).is_err() {
                            continue;
                        }
                        idle_since = None;
                        active.fetch_add(1, Ordering::AcqRel);
                        let shared_for_thread = Arc::clone(&shared);
                        let active_for_thread = Arc::clone(&active);
                        let spawned = std::thread::Builder::new().name("dd-test-conn".into()).spawn(move || {
                            let _guard = ActiveGuard(active_for_thread);
                            serve_connection(stream, shared_for_thread);
                        });
                        if spawned.is_err() {
                            active.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }

        let in_flight = active.load(Ordering::Acquire);
        let alive = parent.alive();
        if in_flight == 0 {
            if !alive {
                break;
            }
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= idle_timeout {
                break;
            }
        } else {
            idle_since = None;
            if !alive {
                let exited = *parent_exited_at.get_or_insert_with(Instant::now);
                if exited.elapsed() >= POST_EXIT_DRAIN_TIMEOUT {
                    break;
                }
            }
        }
    }

    drop(listener);
    let _ = std::fs::remove_file(socket_path);
    shared.shutdown();
    let _ = std::fs::remove_file(&lock_path);
    0
}

struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn serve_connection(stream: UnixStream, shared: Arc<SharedState>) {
    let Ok(output) = stream.try_clone() else {
        return;
    };
    let output = Arc::new(Mutex::new(output));
    let mut lines = BufReader::new(stream).lines();
    let reply = |output: &Arc<Mutex<UnixStream>>, message: Message| {
        let mut out = output.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(out, "{}", message.encode()).and_then(|_| out.flush());
    };
    let warn_output = Arc::clone(&output);
    let warn_sink: dd_test_core::log::WarnSink = Arc::new(move |message: &str| {
        let mut out = warn_output.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(out, "{}", Message::Warn(message.to_string()).encode()).and_then(|_| out.flush());
    });

    dd_test_core::log::with_warn_sink(Some(warn_sink), || {
        let hello = match lines
            .next()
            .map(|line| line.map_err(|e| e.to_string()).and_then(|l| Message::decode(&l)))
        {
            Some(Ok(Message::Hello(hello))) => hello,
            Some(Ok(other)) => {
                reply(&output, Message::Error(format!("expected hello, got {other:?}")));
                return;
            }
            Some(Err(error)) => {
                reply(&output, Message::Error(error));
                return;
            }
            None => return,
        };

        if shared.config().api_key.is_empty() {
            reply(&output, Message::Error("DD_API_KEY is not set".to_string()));
            return;
        }

        let (mut session, mut bootstrap) = AgentSession::start_shared(&hello, &shared);
        session.join_run(&hello);
        bootstrap.shared_session = session.is_shared_run();
        if let Some(attempt) = bootstrap.runner_attempt.as_mut() {
            session.resolve_runner_attempt(attempt);
        }
        reply(&output, Message::Bootstrap(bootstrap));

        for line in lines {
            let Ok(line) = line else { break };
            match Message::decode(&line) {
                Ok(Message::EfdCheck { id, tests, threshold }) => {
                    let faulty = session.efd_check(&tests, threshold);
                    reply(&output, Message::EfdChecked { id, faulty });
                }
                Ok(Message::AtrAdmit { id, test, budget }) => {
                    let admitted = session.atr_admit(&test, budget);
                    reply(&output, Message::AtrAdmitted { id, admitted });
                }
                Ok(Message::Test(record)) => session.record(record),
                Ok(Message::Finish(finish)) => {
                    session.finish(Some(finish));
                    reply(&output, Message::Finished);
                    session.close();
                    return;
                }
                Ok(Message::Cancel) => {
                    debug!("the test binary runs without Datadog, nothing is reported");
                    session.cancel();
                    session.close();
                    return;
                }
                Ok(other) => warn!("unexpected message from the test binary: {other:?}"),
                Err(error) => warn!("invalid message from the test binary: {error}"),
            }
        }
        session.finish(None);
        session.close();
    });
}

fn ensure_private_socket_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|error| format!("could not create daemon socket directory: {error}"))?;
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|error| format!("could not inspect daemon socket directory: {error}"))?;
    let uid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "refusing to use non-private daemon socket directory {}",
            dir.display()
        ));
    }
    Ok(())
}

fn lock_file_path(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn lock_matches_path(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(locked) = file.metadata() else {
        return false;
    };
    let Ok(current) = std::fs::symlink_metadata(path) else {
        return false;
    };
    locked.dev() == current.dev() && locked.ino() == current.ino()
}

fn try_acquire_lock(path: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .ok()?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return None;
    }
    lock_matches_path(&file, path).then_some(file)
}

/// Tracks whether the parent process that owns this invocation is still alive,
/// guarding against zombies and PID reuse on Linux and macOS.
struct ParentWatch {
    pid: u32,
    start: Option<u64>,
}

impl ParentWatch {
    fn new(pid: u32) -> ParentWatch {
        ParentWatch {
            pid,
            start: process_start_time(pid),
        }
    }

    fn alive(&self) -> bool {
        if self.pid == 0 {
            return false;
        }
        if let Some(expected) = self.start {
            return process_start_time(self.pid) == Some(expected);
        }
        let Ok(pid) = libc::pid_t::try_from(self.pid) else {
            return false;
        };
        let rc = unsafe { libc::kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(target_os = "linux")]
fn process_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

#[cfg(target_os = "macos")]
fn process_start_time(pid: u32) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            libc::c_int::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    if info.pbi_status == 5 {
        // SZOMB
        return None;
    }
    Some(
        info.pbi_start_tvsec
            .wrapping_mul(1_000_000)
            .wrapping_add(info.pbi_start_tvusec),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_start_time(_pid: u32) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::new_id;
    use dd_test_core::protocol::{Finish, Hello, Status, TestRecord};
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    fn fake_intake() -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let settings_hits = Arc::new(AtomicUsize::new(0));
        let upload_hits = Arc::new(AtomicUsize::new(0));
        let s = Arc::clone(&settings_hits);
        let u = Arc::clone(&upload_hits);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let s = Arc::clone(&s);
                let u = Arc::clone(&u);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                        let mut length = 0usize;
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = h.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if reader.read_exact(&mut vec![0u8; length]).is_err() {
                            return;
                        }
                        if path.contains("setting") {
                            s.fetch_add(1, Ordering::SeqCst);
                        } else if path.contains("citestcycle") {
                            u.fetch_add(1, Ordering::SeqCst);
                        }
                        let body = r#"{"data":{"attributes":{}}}"#;
                        let _ = write!(
                            reader.get_mut(),
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                    }
                });
            }
        });
        (url, settings_hits, upload_hits)
    }

    fn test_config(url: &str) -> Config {
        Config::from_lookup(|key| match key {
            "DD_API_KEY" => Some("k".into()),
            "DD_CIVISIBILITY_AGENTLESS_URL" => Some(url.to_string()),
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED" => Some("false".into()),
            _ => None,
        })
    }

    fn wait_for_socket(path: &Path) -> UnixStream {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(stream) = UnixStream::connect(path) {
                return stream;
            }
            assert!(Instant::now() < deadline, "daemon did not listen on {}", path.display());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn run_client_session(socket: &Path, name: &str, dir: &Path) {
        let stream = wait_for_socket(socket);
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream).lines();
        let hello = Hello {
            module: "m".into(),
            crate_name: name.into(),
            binary: name.into(),
            rustc_version: "1.91.1".into(),
            library_version: "0.3.0".into(),
            command: "cargo test".into(),
            working_dir: dir.to_string_lossy().to_string(),
            parent_pid: Some(std::process::id()),
        };
        writeln!(writer, "{}", Message::Hello(hello).encode()).unwrap();
        writer.flush().unwrap();
        let reply = Message::decode(&reader.next().unwrap().unwrap()).unwrap();
        assert!(matches!(reply, Message::Bootstrap(_)));

        let record = TestRecord {
            trace_id: new_id(),
            span_id: new_id(),
            suite: "s".into(),
            name: name.into(),
            source_file: None,
            start_line: 0,
            end_line: 0,
            start: 1_000,
            duration: 500,
            tags: BTreeMap::from([("test.status".to_string(), "pass".to_string())]),
            error: None,
            outcome: Some(Status::Pass),
        };
        writeln!(writer, "{}", Message::Test(record).encode()).unwrap();
        writeln!(writer, "{}", Message::Finish(Finish::default()).encode()).unwrap();
        writer.flush().unwrap();
        let done = Message::decode(&reader.next().unwrap().unwrap()).unwrap();
        assert_eq!(done, Message::Finished);
    }

    fn create_private_dir(path: &Path) {
        DirBuilder::new().recursive(true).mode(0o700).create(path).unwrap();
    }

    #[test]
    fn serves_concurrent_and_sequential_connections_then_exits_on_idle() {
        let (url, _settings, uploads) = fake_intake();
        let dir = std::env::temp_dir().join(format!("ddt-test-{:x}", new_id()));
        create_private_dir(&dir);
        let socket = dir.join("d.sock");

        let socket_for_daemon = socket.clone();
        let config = test_config(&url);
        let handle = std::thread::spawn(move || {
            serve_socket(
                &socket_for_daemon,
                std::process::id(),
                config,
                Duration::from_millis(200),
            )
        });

        // Wait for daemon to bind, then verify a second racing daemon exits 0 immediately.
        let _ = wait_for_socket(&socket);
        assert_eq!(
            serve_socket(&socket, std::process::id(), test_config(&url), Duration::from_secs(5)),
            0
        );

        // Run 4 concurrent sessions + 2 sequential sessions.
        std::thread::scope(|scope| {
            for i in 0..4 {
                let socket = &socket;
                let dir = &dir;
                scope.spawn(move || run_client_session(socket, &format!("conc_{i}"), dir));
            }
        });
        run_client_session(&socket, "seq_1", &dir);
        run_client_session(&socket, "seq_2", &dir);

        assert_eq!(handle.join().unwrap(), 0);
        assert_eq!(uploads.load(Ordering::SeqCst), 6);
        assert!(!socket.exists(), "socket file should be cleaned up on shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incomplete_session_uploads_when_client_disconnects_abruptly() {
        let (url, _settings, uploads) = fake_intake();
        let dir = std::env::temp_dir().join(format!("ddt-disc-{:x}", new_id()));
        create_private_dir(&dir);
        let socket = dir.join("d.sock");

        let socket_for_daemon = socket.clone();
        let config = test_config(&url);
        let handle = std::thread::spawn(move || {
            serve_socket(
                &socket_for_daemon,
                std::process::id(),
                config,
                Duration::from_millis(200),
            )
        });

        {
            let stream = wait_for_socket(&socket);
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream).lines();
            let hello = Hello {
                module: "m".into(),
                crate_name: "c".into(),
                binary: "b".into(),
                rustc_version: "1.91.1".into(),
                library_version: "0.3.0".into(),
                command: "cargo test".into(),
                working_dir: dir.to_string_lossy().to_string(),
                parent_pid: Some(std::process::id()),
            };
            writeln!(writer, "{}", Message::Hello(hello).encode()).unwrap();
            writer.flush().unwrap();
            let _ = reader.next().unwrap().unwrap();
            // Drop without sending Finish.
        }

        assert_eq!(handle.join().unwrap(), 0);
        assert_eq!(uploads.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_watch_treats_pid_zero_as_dead_and_pid_one_as_alive() {
        assert!(!ParentWatch::new(0).alive());
        assert!(ParentWatch::new(1).alive());
    }

    #[test]
    fn cleans_up_stale_socket_left_by_crashed_daemon() {
        let (url, _settings, uploads) = fake_intake();
        let dir = std::env::temp_dir().join(format!("ddt-stale-{:x}", new_id()));
        create_private_dir(&dir);
        let socket = dir.join("d.sock");
        // Leave a stale file at the socket path with no lock holder.
        std::fs::write(&socket, b"stale").unwrap();

        let socket_for_daemon = socket.clone();
        let config = test_config(&url);
        let handle = std::thread::spawn(move || {
            serve_socket(
                &socket_for_daemon,
                std::process::id(),
                config,
                Duration::from_millis(200),
            )
        });

        run_client_session(&socket, "after_crash", &dir);
        assert_eq!(handle.join().unwrap(), 0);
        assert_eq!(uploads.load(Ordering::SeqCst), 1);
        assert!(!socket.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_relays_settings_and_upload_warnings_to_client() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut buf = [0u8; 65536];
                    let _ = stream.read(&mut buf);
                    let _ = stream
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad");
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("ddt-warn-{:x}", new_id()));
        create_private_dir(&dir);
        let socket = dir.join("d.sock");
        let socket_for_daemon = socket.clone();
        let config = test_config(&url);
        let handle = std::thread::spawn(move || {
            serve_socket(
                &socket_for_daemon,
                std::process::id(),
                config,
                Duration::from_millis(200),
            )
        });

        let stream = wait_for_socket(&socket);
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream).lines();
        let hello = Hello {
            module: "m".into(),
            crate_name: "c".into(),
            binary: "b".into(),
            rustc_version: "1.91.1".into(),
            library_version: "0.3.0".into(),
            command: "cargo test".into(),
            working_dir: dir.to_string_lossy().to_string(),
            parent_pid: Some(std::process::id()),
        };
        writeln!(writer, "{}", Message::Hello(hello).encode()).unwrap();
        writer.flush().unwrap();

        let mut bootstrap_warns = Vec::new();
        loop {
            match Message::decode(&reader.next().unwrap().unwrap()).unwrap() {
                Message::Warn(msg) => bootstrap_warns.push(msg),
                Message::Bootstrap(_) => break,
                other => panic!("unexpected message before bootstrap: {other:?}"),
            }
        }
        assert!(
            bootstrap_warns
                .iter()
                .any(|m| m.contains("could not fetch Test Optimization settings")),
            "expected settings warning, got {bootstrap_warns:?}"
        );

        let record = TestRecord {
            trace_id: new_id(),
            span_id: new_id(),
            suite: "s".into(),
            name: "t".into(),
            source_file: None,
            start_line: 0,
            end_line: 0,
            start: 1_000,
            duration: 500,
            tags: BTreeMap::from([("test.status".to_string(), "pass".to_string())]),
            error: None,
            outcome: Some(Status::Pass),
        };
        writeln!(writer, "{}", Message::Test(record).encode()).unwrap();
        writeln!(writer, "{}", Message::Finish(Finish::default()).encode()).unwrap();
        writer.flush().unwrap();

        let mut finish_warns = Vec::new();
        loop {
            match Message::decode(&reader.next().unwrap().unwrap()).unwrap() {
                Message::Warn(msg) => finish_warns.push(msg),
                Message::Finished => break,
                other => panic!("unexpected message before finished: {other:?}"),
            }
        }
        assert!(
            finish_warns
                .iter()
                .any(|m| m.contains("could not send test results to Datadog")),
            "expected upload warning, got {finish_warns:?}"
        );

        assert_eq!(handle.join().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_socket_rejects_non_private_directory() {
        let dir = std::env::temp_dir().join(format!("ddt-nonpriv-{:x}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let socket = dir.join("d.sock");

        let rc = serve_socket(
            &socket,
            std::process::id(),
            test_config("http://127.0.0.1:9"),
            Duration::from_millis(50),
        );
        assert_eq!(rc, 1);
        assert!(!socket.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_verification_rejects_unlinked_or_replaced_lock_file() {
        let dir = std::env::temp_dir().join(format!("ddt-lock-{:x}", new_id()));
        create_private_dir(&dir);
        let lock_path = dir.join("d.sock.lock");

        let old_lock = try_acquire_lock(&lock_path).expect("initial lock should succeed");
        assert!(lock_matches_path(&old_lock, &lock_path));
        assert!(
            try_acquire_lock(&lock_path).is_none(),
            "second lock on same file should fail while held"
        );

        std::fs::remove_file(&lock_path).unwrap();
        assert!(
            !lock_matches_path(&old_lock, &lock_path),
            "unlinked lock file must no longer match path"
        );

        let replacement = try_acquire_lock(&lock_path).expect("lock on replacement file should succeed");
        assert!(
            !lock_matches_path(&old_lock, &lock_path),
            "old lock file inode must not match replacement lock file"
        );
        assert!(lock_matches_path(&replacement, &lock_path));
        assert!(
            try_acquire_lock(&lock_path).is_none(),
            "contending lock on replacement file should fail while held"
        );

        drop(replacement);
        drop(old_lock);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
