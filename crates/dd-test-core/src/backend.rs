// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::protocol::{Bootstrap, Finish, Hello, Message, TestId, TestRecord};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(180);
const COORDINATION_TIMEOUT: Duration = Duration::from_secs(10);
const FINISH_TIMEOUT: Duration = Duration::from_secs(120);
const WARN_CHANNEL_CAPACITY: usize = 64;
const WARN_FLUSH_TIMEOUT: Duration = Duration::from_millis(50);
#[cfg(unix)]
const DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// Where test results go and where feature data comes from.
pub trait Backend: Send + Sync {
    fn bootstrap(&self, hello: &Hello) -> Result<Bootstrap, String>;
    fn send(&self, record: TestRecord);
    /// Blocks until every record sent so far is handled.
    fn finish(&self, finish: Finish);
    /// Coordinates Early Flake Detection faulty-session detection across
    /// processes of a shared run. Returns `None` when the run is not shared or
    /// coordination is unavailable, so the caller falls back to in-process
    /// evaluation.
    fn efd_check(&self, _tests: &[(TestId, bool)], _threshold: f64) -> Option<bool> {
        None
    }
    /// Reserves one unit of the session-wide Auto Test Retries budget across
    /// processes of a shared run for `test`. Returns `None` when the run is not
    /// shared or coordination is unavailable, so the caller falls back to its
    /// local counter.
    fn atr_admit(&self, _test: &TestId, _budget: u32) -> Option<bool> {
        None
    }
}

enum Writer {
    Pipe(ChildStdin),
    #[cfg(unix)]
    Socket(std::os::unix::net::UnixStream),
}

impl Writer {
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match self {
            Writer::Pipe(pipe) => pipe.write_all(bytes),
            #[cfg(unix)]
            Writer::Socket(stream) => stream.write_all(bytes),
        }
    }

    fn close(self) {
        match self {
            Writer::Pipe(pipe) => drop(pipe),
            #[cfg(unix)]
            Writer::Socket(stream) => {
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        }
    }
}

/// Talks to the agent over either a shared per-invocation Unix socket daemon
/// or a per-binary `<agent> agent` child process. Messages are written before
/// `send` returns, so they reach the agent even if the test binary exits right
/// after.
pub struct AgentClient {
    rpc: Mutex<()>,
    next_request_id: AtomicU64,
    writer: Mutex<Option<Writer>>,
    replies: Mutex<Receiver<Message>>,
    warn_flush: Mutex<Arc<WarnFlush>>,
    bootstrap_timeout: Duration,
    coordination_timeout: Duration,
    /// Not waited for: after `finished`, the per-binary agent only flushes telemetry.
    child: Mutex<Option<Child>>,
    /// When connected to a daemon socket, kept so `bootstrap` can fall back to
    /// per-binary pipe mode if the daemon drops the connection before accepting
    /// the session.
    fallback_program: Option<PathBuf>,
}

struct WarnFlush {
    pending: Mutex<usize>,
    done: Condvar,
}

impl WarnFlush {
    fn new() -> Arc<WarnFlush> {
        Arc::new(WarnFlush {
            pending: Mutex::new(0),
            done: Condvar::new(),
        })
    }

    fn inc(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *pending += 1;
    }

    fn dec(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *pending = pending.saturating_sub(1);
        if *pending == 0 {
            self.done.notify_all();
        }
    }

    fn wait(&self, timeout: Duration) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if *pending == 0 {
            return;
        }
        let deadline = Instant::now() + timeout;
        while *pending > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            let (guard, result) = self
                .done
                .wait_timeout(pending, remaining)
                .unwrap_or_else(|e| e.into_inner());
            pending = guard;
            if result.timed_out() {
                return;
            }
        }
    }
}

enum BootstrapError {
    Disconnected,
    Failed(String),
}

impl AgentClient {
    /// Connects to (or starts) a shared per-invocation daemon on Unix when
    /// eligible, falling back cleanly to per-binary pipe mode.
    pub fn connect_or_spawn(program: &Path, parent_pid: Option<u32>) -> Result<AgentClient, String> {
        #[cfg(unix)]
        if use_daemon() {
            if let Some(ppid) = parent_pid {
                if let Some(socket_path) = daemon_socket_path(program, ppid) {
                    if let Ok(stream) = connect_or_start_daemon(program, &socket_path, ppid) {
                        if let Ok(client) = AgentClient::from_unix_stream(stream, Some(program.to_path_buf())) {
                            return Ok(client);
                        }
                    }
                }
            }
        }
        #[cfg(not(unix))]
        let _ = parent_pid;
        AgentClient::spawn(program)
    }

    pub fn spawn(program: &Path) -> Result<AgentClient, String> {
        let mut child = Command::new(program)
            .arg("agent")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("starting {}: {e}", program.display()))?;
        let stdin = child.stdin.take().ok_or("agent has no stdin")?;
        let stdout = child.stdout.take().ok_or("agent has no stdout")?;
        let (replies, warn_flush) = spawn_reader(stdout)?;

        Ok(AgentClient {
            rpc: Mutex::new(()),
            next_request_id: AtomicU64::new(1),
            writer: Mutex::new(Some(Writer::Pipe(stdin))),
            replies: Mutex::new(replies),
            warn_flush: Mutex::new(warn_flush),
            bootstrap_timeout: BOOTSTRAP_TIMEOUT,
            coordination_timeout: COORDINATION_TIMEOUT,
            child: Mutex::new(Some(child)),
            fallback_program: None,
        })
    }

    #[cfg(unix)]
    fn from_unix_stream(
        stream: std::os::unix::net::UnixStream,
        fallback_program: Option<PathBuf>,
    ) -> Result<AgentClient, String> {
        let reader_stream = stream.try_clone().map_err(|e| e.to_string())?;
        let (replies, warn_flush) = spawn_reader(reader_stream)?;
        Ok(AgentClient {
            rpc: Mutex::new(()),
            next_request_id: AtomicU64::new(1),
            writer: Mutex::new(Some(Writer::Socket(stream))),
            replies: Mutex::new(replies),
            warn_flush: Mutex::new(warn_flush),
            bootstrap_timeout: BOOTSTRAP_TIMEOUT,
            coordination_timeout: COORDINATION_TIMEOUT,
            child: Mutex::new(None),
            fallback_program,
        })
    }

    fn try_write(&self, message: &Message, warn_on_error: bool) -> bool {
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stream) = writer.as_mut() else {
            return false;
        };
        let mut line = message.encode();
        line.push('\n');
        if stream.write_all(line.as_bytes()).is_err() {
            if warn_on_error {
                warn!("lost the connection to the Datadog test agent");
            }
            *writer = None;
            return false;
        }
        true
    }

    fn write(&self, message: &Message) {
        self.try_write(message, true);
    }

    fn reply(&self, timeout: Duration) -> Result<Message, RecvTimeoutError> {
        self.replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recv_timeout(timeout)
    }

    /// Waits for a reply that satisfies `matches`, discarding stale coordination
    /// replies left behind by earlier timed-out requests.
    fn reply_matching(
        &self,
        timeout: Duration,
        mut matches: impl FnMut(&Message) -> bool,
    ) -> Result<Message, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let replies = self.replies.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(RecvTimeoutError::Timeout);
            };
            let message = replies.recv_timeout(remaining)?;
            if matches(&message) {
                return Ok(message);
            }
            debug!("discarding stale agent reply: {message:?}");
        }
    }

    fn bootstrap_once(&self, hello: &Hello, warn_on_write_error: bool) -> Result<Bootstrap, BootstrapError> {
        if !self.try_write(&Message::Hello(hello.clone()), warn_on_write_error) {
            return Err(BootstrapError::Disconnected);
        }
        match self.reply(self.bootstrap_timeout) {
            Ok(Message::Bootstrap(bootstrap)) => Ok(bootstrap),
            Ok(Message::Error(error)) => Err(BootstrapError::Failed(error)),
            Ok(other) => Err(BootstrapError::Failed(format!("unexpected agent reply {other:?}"))),
            Err(RecvTimeoutError::Disconnected) => Err(BootstrapError::Disconnected),
            Err(RecvTimeoutError::Timeout) => {
                self.write(&Message::Cancel);
                Err(BootstrapError::Failed(reply_error(
                    RecvTimeoutError::Timeout,
                    self.bootstrap_timeout,
                )))
            }
        }
    }

    fn fallback_to_pipe(&self, program: &Path) -> Result<(), String> {
        let pipe = AgentClient::spawn(program)?;
        let new_writer = pipe.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        let new_child = pipe.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        let new_replies = pipe.replies.into_inner().unwrap_or_else(|e| e.into_inner());
        let new_warn_flush = pipe.warn_flush.into_inner().unwrap_or_else(|e| e.into_inner());
        *self.writer.lock().unwrap_or_else(|e| e.into_inner()) = new_writer;
        *self.replies.lock().unwrap_or_else(|e| e.into_inner()) = new_replies;
        *self.warn_flush.lock().unwrap_or_else(|e| e.into_inner()) = new_warn_flush;
        *self.child.lock().unwrap_or_else(|e| e.into_inner()) = new_child;
        Ok(())
    }
}

fn spawn_reader<R: std::io::Read + Send + 'static>(reader: R) -> Result<(Receiver<Message>, Arc<WarnFlush>), String> {
    spawn_reader_with(reader, |message| warn!("{message}"))
}

fn spawn_reader_with<R, F>(reader: R, emit_warn: F) -> Result<(Receiver<Message>, Arc<WarnFlush>), String>
where
    R: std::io::Read + Send + 'static,
    F: Fn(String) + Send + 'static,
{
    let (replies_tx, replies) = mpsc::channel();
    let warn_flush = WarnFlush::new();
    let warn_flush_for_reader = Arc::clone(&warn_flush);
    std::thread::Builder::new()
        .name("dd-test-agent-reader".into())
        .spawn(move || {
            let mut emit_warn = Some(emit_warn);
            let mut warn_tx: Option<mpsc::SyncSender<String>> = None;
            let mut queue_warn = |message: String| {
                if warn_tx.is_none() {
                    if let Some(emit) = emit_warn.take() {
                        let (tx, rx) = mpsc::sync_channel::<String>(WARN_CHANNEL_CAPACITY);
                        let flush = Arc::clone(&warn_flush_for_reader);
                        if std::thread::Builder::new()
                            .name("dd-test-warn".into())
                            .spawn(move || {
                                for msg in rx {
                                    emit(msg);
                                    flush.dec();
                                }
                            })
                            .is_ok()
                        {
                            warn_tx = Some(tx);
                        }
                    }
                }
                if let Some(tx) = &warn_tx {
                    warn_flush_for_reader.inc();
                    if tx.try_send(message).is_err() {
                        warn_flush_for_reader.dec();
                    }
                }
            };

            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { return };
                match Message::decode(&line) {
                    Ok(Message::Warn(message)) => queue_warn(message),
                    Ok(message) => {
                        if replies_tx.send(message).is_err() {
                            return;
                        }
                    }
                    Err(error) => queue_warn(format!("invalid message from the Datadog test agent: {error}")),
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok((replies, warn_flush))
}

impl Backend for AgentClient {
    fn bootstrap(&self, hello: &Hello) -> Result<Bootstrap, String> {
        let _rpc = self.rpc.lock().unwrap_or_else(|e| e.into_inner());
        let has_fallback = self.fallback_program.is_some();
        match self.bootstrap_once(hello, !has_fallback) {
            Ok(bootstrap) => Ok(bootstrap),
            Err(BootstrapError::Failed(error)) => Err(error),
            Err(BootstrapError::Disconnected) => {
                if let Some(program) = &self.fallback_program {
                    self.fallback_to_pipe(program)?;
                    match self.bootstrap_once(hello, true) {
                        Ok(bootstrap) => Ok(bootstrap),
                        Err(BootstrapError::Failed(error)) => Err(error),
                        Err(BootstrapError::Disconnected) => {
                            Err(reply_error(RecvTimeoutError::Disconnected, self.bootstrap_timeout))
                        }
                    }
                } else {
                    Err(reply_error(RecvTimeoutError::Disconnected, self.bootstrap_timeout))
                }
            }
        }
    }

    fn send(&self, record: TestRecord) {
        self.write(&Message::Test(record));
    }

    fn finish(&self, finish: Finish) {
        let _rpc = self.rpc.lock().unwrap_or_else(|e| e.into_inner());
        self.write(&Message::Finish(finish));
        if let Some(writer) = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            writer.close();
        }
        match self.reply_matching(FINISH_TIMEOUT, |message| {
            !matches!(message, Message::EfdChecked { .. } | Message::AtrAdmitted { .. })
        }) {
            Ok(Message::Finished) => {
                let flush = Arc::clone(&self.warn_flush.lock().unwrap_or_else(|e| e.into_inner()));
                flush.wait(WARN_FLUSH_TIMEOUT);
            }
            Ok(other) => warn!("unexpected agent reply {other:?}"),
            Err(error) => warn!("test results may be incomplete: {}", reply_error(error, FINISH_TIMEOUT)),
        }
    }

    fn efd_check(&self, tests: &[(TestId, bool)], threshold: f64) -> Option<bool> {
        let _rpc = self.rpc.lock().unwrap_or_else(|e| e.into_inner());
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        if !self.try_write(
            &Message::EfdCheck {
                id,
                tests: tests.to_vec(),
                threshold,
            },
            false,
        ) {
            return None;
        }
        match self.reply_matching(self.coordination_timeout, |message| match message {
            Message::EfdChecked { id: reply_id, .. } => *reply_id == id,
            Message::AtrAdmitted { .. } => false,
            _ => true,
        }) {
            Ok(Message::EfdChecked { faulty, .. }) => faulty,
            _ => None,
        }
    }

    fn atr_admit(&self, test: &TestId, budget: u32) -> Option<bool> {
        let _rpc = self.rpc.lock().unwrap_or_else(|e| e.into_inner());
        let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        if !self.try_write(
            &Message::AtrAdmit {
                id,
                test: test.clone(),
                budget,
            },
            false,
        ) {
            return None;
        }
        match self.reply_matching(self.coordination_timeout, |message| match message {
            Message::AtrAdmitted { id: reply_id, .. } => *reply_id == id,
            Message::EfdChecked { .. } => false,
            _ => true,
        }) {
            Ok(Message::AtrAdmitted { admitted, .. }) => admitted,
            _ => None,
        }
    }
}

fn reply_error(error: RecvTimeoutError, timeout: Duration) -> String {
    match error {
        RecvTimeoutError::Timeout => format!("no answer from the agent after {}s", timeout.as_secs()),
        RecvTimeoutError::Disconnected => "the agent exited".to_string(),
    }
}

#[cfg(unix)]
fn use_daemon() -> bool {
    if std::env::var_os("DD_TEST_AGENT").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if std::env::var_os("NEXTEST_RUN_ID").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if crate::env::flag("DD_TRACE_DEBUG").unwrap_or(false) {
        return false;
    }
    crate::env::flag("DD_TEST_AGENT_DAEMON").unwrap_or(true)
}

#[cfg(unix)]
fn current_euid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

#[cfg(unix)]
fn is_daemon_key_env(key: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "DD_",
        "GIT_",
        "GITHUB_",
        "CI_",
        "APPVEYOR_",
        "BITBUCKET_",
        "BITRISE_",
        "BITRISEIO_",
        "BUDDY_",
        "BUILDKITE_",
        "CIRCLE_",
        "SYSTEM_",
        "BUILD_",
        "TEAMCITY_",
        "CF_",
        "TRAVIS_",
        "CODEBUILD_",
        "DRONE_",
    ];
    const EXACT: &[&str] = &[
        "CI",
        "APPVEYOR",
        "TF_BUILD",
        "BUDDY",
        "BUILDKITE",
        "CIRCLECI",
        "GITLAB_CI",
        "JENKINS_URL",
        "TRAVIS",
        "DRONE",
        "JOB_CHECK_RUN_ID",
        "JOB_NAME",
        "WORKSPACE",
        "NODE_NAME",
        "NODE_LABELS",
        "CHANGE_ID",
        "CHANGE_TARGET",
        "HOME",
    ];
    PREFIXES.iter().any(|prefix| key.starts_with(prefix))
        || EXACT.contains(&key)
        || key.eq_ignore_ascii_case("HTTP_PROXY")
        || key.eq_ignore_ascii_case("HTTPS_PROXY")
        || key.eq_ignore_ascii_case("NO_PROXY")
        || key.eq_ignore_ascii_case("ALL_PROXY")
}

#[cfg(unix)]
fn daemon_env_hash(program: &Path, parent_pid: u32) -> u64 {
    daemon_env_hash_iter(program, parent_pid, std::env::vars_os())
}

#[cfg(unix)]
fn daemon_env_hash_iter<I, K, V>(program: &Path, parent_pid: u32, vars: I) -> u64
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<std::ffi::OsString>,
    V: Into<std::ffi::OsString>,
{
    let mut filtered: Vec<(std::ffi::OsString, std::ffi::OsString)> = vars
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .filter(|(k, _)| is_daemon_key_env(&k.to_string_lossy()))
        .collect();
    filtered.sort();
    daemon_env_hash_from(program, parent_pid, &filtered)
}

#[cfg(unix)]
fn daemon_env_hash_from(
    program: &Path,
    parent_pid: u32,
    sorted_vars: &[(impl AsRef<std::ffi::OsStr>, impl AsRef<std::ffi::OsStr>)],
) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x00000100000001b3;
    let mut hash = FNV_OFFSET;
    let mut mix = |bytes: &[u8]| {
        for &byte in (bytes.len() as u64).to_le_bytes().iter().chain(bytes) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    };
    mix(&crate::protocol::VERSION.to_le_bytes());
    mix(program.as_os_str().as_encoded_bytes());
    mix(&parent_pid.to_le_bytes());
    for (k, v) in sorted_vars {
        mix(k.as_ref().as_encoded_bytes());
        mix(v.as_ref().as_encoded_bytes());
    }
    hash
}

#[cfg(unix)]
fn ensure_private_daemon_dir(dir: &Path, uid: u32) -> bool {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    if std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .is_err()
    {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0
}

#[cfg(unix)]
fn daemon_socket_path(program: &Path, parent_pid: u32) -> Option<PathBuf> {
    let uid = current_euid();
    let dir = std::env::temp_dir().join(format!("ddt-{uid}"));
    if !ensure_private_daemon_dir(&dir, uid) {
        return None;
    }
    let hash = daemon_env_hash(program, parent_pid);
    let socket = dir.join(format!("a-{parent_pid}-{hash:016x}.sock"));
    // Keep well under macOS's 104-byte sun_path limit.
    (socket.as_os_str().as_encoded_bytes().len() < 100).then_some(socket)
}

#[cfg(unix)]
fn connect_or_start_daemon(
    program: &Path,
    socket_path: &Path,
    parent_pid: u32,
) -> Result<std::os::unix::net::UnixStream, String> {
    use std::os::unix::net::UnixStream;
    use std::time::Instant;

    if let Ok(stream) = UnixStream::connect(socket_path) {
        return Ok(stream);
    }

    let mut child = Command::new(program)
        .arg("daemon")
        .arg(socket_path)
        .arg(parent_pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("starting daemon {}: {e}", program.display()))?;

    let deadline = Instant::now() + DAEMON_CONNECT_TIMEOUT;
    let mut backoff = Duration::from_millis(1);
    loop {
        if let Ok(stream) = UnixStream::connect(socket_path) {
            return Ok(stream);
        }
        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                return Err(format!("daemon exited with {status}"));
            }
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for daemon socket".to_string());
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_millis(10));
    }
}

/// The agent executable: `DD_TEST_AGENT`, then the wrapper that built the
/// harness, then `dd-test-wrapper` on `PATH`.
pub fn locate_agent(built_by: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("DD_TEST_AGENT").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    if let Some(path) = built_by.map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(path);
    }
    let name = if cfg!(windows) {
        "dd-test-wrapper.exe"
    } else {
        "dd-test-wrapper"
    };
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(name))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .find(|candidate| candidate.is_file())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Writes an executable script in a child process so the test process never
    /// holds a writable file descriptor to the script inode while sibling test
    /// threads fork and exec (which otherwise causes `ETXTBSY` on Linux).
    fn write_executable_script(path: &Path, script: &str) {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "--"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn a_late_bootstrap_cancels_the_session() {
        let dir = std::env::temp_dir().join(format!("dd-test-backend-{:x}", crate::ids::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = dir.join("agent");
        let received = dir.join("stdin");
        let finished = Message::Finished.encode();
        write_executable_script(
            &agent,
            &format!(
                "#!/bin/sh\nIFS= read -r first\nIFS= read -r second\nprintf '%s\\n%s\\n' \"$first\" \"$second\" > '{}'\nprintf '%s\\n' '{finished}'\n",
                received.display()
            ),
        );

        let mut client = AgentClient::spawn(&agent).unwrap();
        client.bootstrap_timeout = Duration::from_millis(100);
        let hello = Hello {
            module: "m".into(),
            crate_name: "c".into(),
            binary: "b".into(),
            rustc_version: "1".into(),
            library_version: "0".into(),
            command: "cargo test".into(),
            working_dir: ".".into(),
            parent_pid: None,
        };
        assert!(client.bootstrap(&hello).unwrap_err().contains("no answer"));
        assert!(
            matches!(client.reply(Duration::from_secs(10)), Ok(Message::Finished)),
            "the agent signals after receiving hello and cancel"
        );
        drop(client);

        let expected = format!("{}\n{}\n", Message::Hello(hello).encode(), Message::Cancel.encode());
        assert_eq!(std::fs::read_to_string(&received).unwrap(), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_key_isolates_environment_program_and_parent_pid() {
        let program = Path::new("/usr/bin/dd-test-wrapper");
        let base = vec![
            ("DD_API_KEY".to_string(), "k1".to_string()),
            ("DD_ENV".to_string(), "ci".to_string()),
            ("DD_SITE".to_string(), "datadoghq.com".to_string()),
        ];
        let h0 = daemon_env_hash_from(program, 100, &base);
        assert_eq!(h0, daemon_env_hash_from(program, 100, &base));
        assert_ne!(h0, daemon_env_hash_from(program, 101, &base));
        assert_ne!(h0, daemon_env_hash_from(Path::new("/opt/dd-test-wrapper"), 100, &base));

        let mut diff_key = base.clone();
        diff_key[0].1 = "k2".to_string();
        assert_ne!(h0, daemon_env_hash_from(program, 100, &diff_key));

        let mut diff_site = base.clone();
        diff_site[2].1 = "datadoghq.eu".to_string();
        assert_ne!(h0, daemon_env_hash_from(program, 100, &diff_site));

        let mut with_url = base.clone();
        with_url.push((
            "DD_CIVISIBILITY_AGENTLESS_URL".to_string(),
            "http://127.0.0.1:9999".to_string(),
        ));
        with_url.sort();
        assert_ne!(h0, daemon_env_hash_from(program, 100, &with_url));
    }

    #[test]
    fn connect_or_spawn_falls_back_to_pipe_when_daemon_fails() {
        let dir = std::env::temp_dir().join(format!("dd-test-fallback-{:x}", crate::ids::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = dir.join("agent");
        let bootstrap = Message::Bootstrap(Bootstrap::default()).encode();
        let finished = Message::Finished.encode();
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"daemon\" ]; then exit 1; fi\nread line\nprintf '%s\\n' '{bootstrap}'\nread line\nprintf '%s\\n' '{finished}'\n"
        );
        write_executable_script(&agent, &script);

        let client = AgentClient::connect_or_spawn(&agent, Some(std::process::id())).unwrap();
        let hello = Hello {
            module: "m".into(),
            crate_name: "c".into(),
            binary: "b".into(),
            rustc_version: "1".into(),
            library_version: "0".into(),
            command: "cargo test".into(),
            working_dir: ".".into(),
            parent_pid: Some(std::process::id()),
        };
        client.bootstrap(&hello).expect("bootstrap should fall back to pipe");
        client.finish(Finish::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_env_hash_handles_non_utf8_env_vars() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let program = Path::new("/usr/bin/dd-test-wrapper");
        let bad_bytes = OsString::from_vec(vec![0xff, 0xfe, b'a']);
        let other_bad = OsString::from_vec(vec![0xff, 0xfe, b'b']);

        let base = vec![(OsString::from("DD_API_KEY"), OsString::from("k1"))];
        let with_unrelated = vec![
            (OsString::from("DD_API_KEY"), OsString::from("k1")),
            (OsString::from("UNRELATED_BIN"), bad_bytes.clone()),
        ];
        let with_dd_bad_a = vec![
            (OsString::from("DD_API_KEY"), OsString::from("k1")),
            (OsString::from("DD_CUSTOM"), bad_bytes),
        ];
        let with_dd_bad_b = vec![
            (OsString::from("DD_API_KEY"), OsString::from("k1")),
            (OsString::from("DD_CUSTOM"), other_bad),
        ];

        let h_base = daemon_env_hash_iter(program, 100, base);
        assert_eq!(h_base, daemon_env_hash_iter(program, 100, with_unrelated));
        let h_a = daemon_env_hash_iter(program, 100, with_dd_bad_a);
        let h_b = daemon_env_hash_iter(program, 100, with_dd_bad_b);
        assert_ne!(h_base, h_a);
        assert_ne!(h_a, h_b);
    }

    #[test]
    fn daemon_key_isolates_ci_provider_metadata() {
        let program = Path::new("/usr/bin/dd-test-wrapper");
        let base = vec![("DD_API_KEY", "k1"), ("GITHUB_JOB", "unit"), ("GITHUB_RUN_ID", "100")];
        let h0 = daemon_env_hash_iter(program, 42, base.clone());

        for (key, value) in [
            ("GITHUB_JOB", "integration"),
            ("GITHUB_RUN_ID", "101"),
            ("CI_JOB_ID", "job-2"),
            ("BUILDKITE_JOB_ID", "bk-2"),
            ("CIRCLE_JOB", "test-2"),
            ("JOB_NAME", "jenkins-job"),
            ("WORKSPACE", "/ws/2"),
            ("HOME", "/home/other"),
        ] {
            let mut vars = base.clone();
            vars.push((key, value));
            assert_ne!(
                h0,
                daemon_env_hash_iter(program, 42, vars),
                "expected {key} to affect daemon key"
            );
        }
    }

    #[test]
    fn bootstrap_falls_back_to_pipe_when_daemon_drops_handshake() {
        use std::os::unix::net::{UnixListener, UnixStream};

        let dir = std::env::temp_dir().join(format!("dd-test-drop-hs-{:x}", crate::ids::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("closing.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let stream = UnixStream::connect(&socket).unwrap();
        // Simulate the daemon closing its listener right after the client connected.
        drop(listener);

        let agent = dir.join("agent");
        let bootstrap = Message::Bootstrap(Bootstrap::default()).encode();
        let finished = Message::Finished.encode();
        let script =
            format!("#!/bin/sh\nread line\nprintf '%s\\n' '{bootstrap}'\nread line\nprintf '%s\\n' '{finished}'\n");
        write_executable_script(&agent, &script);

        let client = AgentClient::from_unix_stream(stream, Some(agent)).unwrap();
        let hello = Hello {
            module: "m".into(),
            crate_name: "c".into(),
            binary: "b".into(),
            rustc_version: "1".into(),
            library_version: "0".into(),
            command: "cargo test".into(),
            working_dir: ".".into(),
            parent_pid: Some(std::process::id()),
        };
        client.bootstrap(&hello).expect("bootstrap should fall back to pipe");
        client.finish(Finish::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reader_surfaces_warn_messages_before_reply() {
        let payload = format!(
            "{}\n{}\n",
            Message::Warn("settings failed".into()).encode(),
            Message::Bootstrap(Bootstrap::default()).encode(),
        );
        let (warn_tx, warn_rx) = mpsc::channel();
        let (replies, warn_flush) = spawn_reader_with(std::io::Cursor::new(payload), move |msg| {
            let _ = warn_tx.send(msg);
        })
        .unwrap();
        let reply = replies.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(reply, Message::Bootstrap(Bootstrap::default()));
        warn_flush.wait(Duration::from_secs(2));
        assert_eq!(warn_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "settings failed");
    }

    #[test]
    fn reader_delivers_finished_while_stderr_is_locked() {
        let _stderr_guard = std::io::stderr().lock();
        let payload = format!(
            "{}\n{}\n",
            Message::Warn("upload failed".into()).encode(),
            Message::Finished.encode(),
        );
        let (replies, warn_flush) = spawn_reader(std::io::Cursor::new(payload)).unwrap();
        let reply = replies.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(reply, Message::Finished);
        // Bounded flush returns promptly even while stderr remains locked.
        let start = Instant::now();
        warn_flush.wait(WARN_FLUSH_TIMEOUT);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn ensure_private_daemon_dir_rejects_non_private_permissions_and_symlinks() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        let base = std::env::temp_dir().join(format!("dd-test-priv-dir-{:x}", crate::ids::new_id()));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base)
            .unwrap();
        let uid = current_euid();

        let private_dir = base.join("private");
        assert!(ensure_private_daemon_dir(&private_dir, uid));

        let shared_dir = base.join("shared");
        std::fs::create_dir(&shared_dir).unwrap();
        std::fs::set_permissions(&shared_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!ensure_private_daemon_dir(&shared_dir, uid));

        let group_writable = base.join("group-writable");
        std::fs::create_dir(&group_writable).unwrap();
        std::fs::set_permissions(&group_writable, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(!ensure_private_daemon_dir(&group_writable, uid));

        let link_path = base.join("link");
        std::os::unix::fs::symlink(&private_dir, &link_path).unwrap();
        assert!(!ensure_private_daemon_dir(&link_path, uid));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn late_coordination_reply_is_not_consumed_by_later_requests() {
        let dir = std::env::temp_dir().join(format!("dd-test-late-reply-{:x}", crate::ids::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = dir.join("agent");
        let finished_marker = dir.join("finished");
        let efd_late = Message::EfdChecked {
            id: 1,
            faulty: Some(true),
        }
        .encode();
        let atr_denied = Message::AtrAdmitted {
            id: 2,
            admitted: Some(false),
        }
        .encode();
        let finished = Message::Finished.encode();
        // Reply to EfdCheck (id=1) after the client times out, then reply to
        // AtrAdmit (id=2) with admitted=false, then wait briefly before Finished
        // and write a marker so we verify finish() waited for Finished.
        let script = format!(
            "#!/bin/sh\nread line\nsleep 0.25\nprintf '%s\\n' '{efd_late}'\nread line\nprintf '%s\\n' '{atr_denied}'\nread line\nsleep 0.1\ntouch '{}'\nprintf '%s\\n' '{finished}'\n",
            finished_marker.display()
        );
        write_executable_script(&agent, &script);

        let mut client = AgentClient::spawn(&agent).unwrap();
        client.coordination_timeout = Duration::from_millis(80);
        // EFD check times out -> falls back to None.
        assert_eq!(
            client.efd_check(&[(("s".to_string(), "t".to_string()), true)], 30.0),
            None
        );
        // Give the late EfdChecked(id=1) time to arrive in the reply channel.
        std::thread::sleep(Duration::from_millis(300));
        // Subsequent ATR check must discard the late EfdChecked(id=1) and read
        // its own AtrAdmitted(id=2, admitted=false).
        client.coordination_timeout = Duration::from_secs(5);
        assert_eq!(client.atr_admit(&("s".to_string(), "t".to_string()), 1), Some(false));
        // finish() must wait for Finished rather than returning early on any stale reply.
        client.finish(Finish::default());
        assert!(
            finished_marker.exists(),
            "finish() must wait until the agent sends Finished"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
