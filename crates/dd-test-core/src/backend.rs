// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::protocol::{Bootstrap, Finish, Hello, Message, TestRecord};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::time::Duration;

const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(180);
const FINISH_TIMEOUT: Duration = Duration::from_secs(120);
#[cfg(unix)]
const DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// Where test results go and where feature data comes from.
pub trait Backend: Send + Sync {
    fn bootstrap(&self, hello: &Hello) -> Result<Bootstrap, String>;
    fn send(&self, record: TestRecord);
    /// Blocks until every record sent so far is handled.
    fn finish(&self, finish: Finish);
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
    writer: Mutex<Option<Writer>>,
    replies: Mutex<Receiver<Message>>,
    bootstrap_timeout: Duration,
    /// Not waited for: after `finished`, the per-binary agent only flushes telemetry.
    _child: Option<Child>,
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
                        if let Ok(client) = AgentClient::from_unix_stream(stream) {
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
        let replies = spawn_reader(stdout)?;

        Ok(AgentClient {
            writer: Mutex::new(Some(Writer::Pipe(stdin))),
            replies: Mutex::new(replies),
            bootstrap_timeout: BOOTSTRAP_TIMEOUT,
            _child: Some(child),
        })
    }

    #[cfg(unix)]
    fn from_unix_stream(stream: std::os::unix::net::UnixStream) -> Result<AgentClient, String> {
        let reader_stream = stream.try_clone().map_err(|e| e.to_string())?;
        let replies = spawn_reader(reader_stream)?;
        Ok(AgentClient {
            writer: Mutex::new(Some(Writer::Socket(stream))),
            replies: Mutex::new(replies),
            bootstrap_timeout: BOOTSTRAP_TIMEOUT,
            _child: None,
        })
    }

    fn write(&self, message: &Message) {
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stream) = writer.as_mut() else { return };
        let mut line = message.encode();
        line.push('\n');
        if stream.write_all(line.as_bytes()).is_err() {
            warn!("lost the connection to the Datadog test agent");
            *writer = None;
        }
    }

    fn reply(&self, timeout: Duration) -> Result<Message, RecvTimeoutError> {
        self.replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recv_timeout(timeout)
    }
}

fn spawn_reader<R: std::io::Read + Send + 'static>(reader: R) -> Result<Receiver<Message>, String> {
    let (replies_tx, replies) = mpsc::channel();
    std::thread::Builder::new()
        .name("dd-test-agent-reader".into())
        .spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { return };
                match Message::decode(&line) {
                    Ok(message) => {
                        if replies_tx.send(message).is_err() {
                            return;
                        }
                    }
                    Err(error) => warn!("invalid message from the Datadog test agent: {error}"),
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(replies)
}

impl Backend for AgentClient {
    fn bootstrap(&self, hello: &Hello) -> Result<Bootstrap, String> {
        self.write(&Message::Hello(hello.clone()));
        match self.reply(self.bootstrap_timeout) {
            Ok(Message::Bootstrap(bootstrap)) => Ok(bootstrap),
            Ok(Message::Error(error)) => Err(error),
            Ok(other) => Err(format!("unexpected agent reply {other:?}")),
            Err(error) => {
                if error == RecvTimeoutError::Timeout {
                    self.write(&Message::Cancel);
                }
                Err(reply_error(error, self.bootstrap_timeout))
            }
        }
    }

    fn send(&self, record: TestRecord) {
        self.write(&Message::Test(record));
    }

    fn finish(&self, finish: Finish) {
        self.write(&Message::Finish(finish));
        if let Some(writer) = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            writer.close();
        }
        match self.reply(FINISH_TIMEOUT) {
            Ok(Message::Finished) => {}
            Ok(other) => warn!("unexpected agent reply {other:?}"),
            Err(error) => warn!("test results may be incomplete: {}", reply_error(error, FINISH_TIMEOUT)),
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
    key.starts_with("DD_")
        || key.starts_with("GIT_")
        || key == "CI"
        || key.eq_ignore_ascii_case("HTTP_PROXY")
        || key.eq_ignore_ascii_case("HTTPS_PROXY")
        || key.eq_ignore_ascii_case("NO_PROXY")
        || key.eq_ignore_ascii_case("ALL_PROXY")
}

#[cfg(unix)]
fn daemon_env_hash(program: &Path, parent_pid: u32) -> u64 {
    let mut vars: Vec<(String, String)> = std::env::vars().filter(|(k, _)| is_daemon_key_env(k)).collect();
    vars.sort();
    daemon_env_hash_from(program, parent_pid, &vars)
}

#[cfg(unix)]
fn daemon_env_hash_from(program: &Path, parent_pid: u32, sorted_vars: &[(String, String)]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x00000100000001b3;
    let mut hash = FNV_OFFSET;
    let mut mix = |bytes: &[u8]| {
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(FNV_PRIME);
    };
    mix(&crate::protocol::VERSION.to_le_bytes());
    mix(program.as_os_str().as_encoded_bytes());
    mix(&parent_pid.to_le_bytes());
    for (k, v) in sorted_vars {
        mix(k.as_bytes());
        mix(v.as_bytes());
    }
    hash
}

#[cfg(unix)]
fn daemon_socket_path(program: &Path, parent_pid: u32) -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let uid = current_euid();
    let dir = std::env::temp_dir().join(format!("ddt-{uid}"));
    if std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .is_err()
    {
        return None;
    }
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() || meta.uid() != uid {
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
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    #[test]
    fn a_late_bootstrap_cancels_the_session() {
        let dir = std::env::temp_dir().join(format!("dd-test-backend-{:x}", crate::ids::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = dir.join("agent");
        let received = dir.join("stdin");
        std::fs::write(&agent, format!("#!/bin/sh\ncat > '{}'\n", received.display())).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();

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
        drop(client);

        let expected = format!("{}\n{}\n", Message::Hello(hello).encode(), Message::Cancel.encode());
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read_to_string(&received).unwrap_or_default() != expected {
            assert!(Instant::now() < deadline, "the agent receives hello, then cancel");
            std::thread::sleep(Duration::from_millis(10));
        }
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
        std::fs::write(&agent, script).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();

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
        assert!(client.bootstrap(&hello).is_ok());
        client.finish(Finish::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
