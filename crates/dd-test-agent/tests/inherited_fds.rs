// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! A `cargo nextest run` reports one session from the finalizer, which outlives
//! the test binary. A descriptor the agent inherited from that binary keeps the
//! output pipes of the run open, and nextest reports a leak on the pipes.

#![cfg(unix)]

use dd_test_agent::ids::new_id;
use dd_test_core::protocol::{Finish, Hello, Message, Status, TestRecord};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The descriptor the test binary hands over, past the three the agent sets up itself.
const INHERITED_FD: libc::c_int = 71;
/// nextest gives up on the pipes of a test long before this.
const EOF_TIMEOUT: Duration = Duration::from_millis(1_000);
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);
const RUN_ID: &str = "0123456789abcdef-0001";

/// Runs the agent without a libtest teardown after it closed the descriptors it inherited.
#[test]
#[ignore]
fn agent_child() {
    std::process::exit(dd_test_agent::run());
}

/// Stands in for `cargo nextest`, which the agent waits for before it reports the run.
#[test]
#[ignore]
fn nextest_parent_child() {
    std::thread::sleep(Duration::from_secs(60));
}

#[test]
fn closes_the_descriptors_the_test_binary_hands_over() {
    let dir = TempDir::new("inherited-fds");
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let url = serve(&recorded);

    let mut parent = Process::new(
        nextest_parent_command(dir.path())
            .spawn()
            .expect("the fake nextest starts"),
    );
    let (read_end, write_end) = pipe();
    let read_end = CloseFd(read_end);
    let write_end = CloseFd(write_end);
    let mut agent = Process::new(
        agent_command(dir.path(), &url, write_end.0)
            .spawn()
            .expect("the agent starts"),
    );
    drop(write_end);

    let mut stdin = agent.child().stdin.take().unwrap();
    let replies = read_replies(agent.child().stdout.take().unwrap());
    send(&mut stdin, Message::Hello(hello(dir.path(), parent.id())));
    assert!(
        matches!(reply(&replies), Message::Bootstrap(_)),
        "the agent answers hello"
    );
    send(&mut stdin, Message::Test(test_record()));
    send(&mut stdin, Message::Finish(Finish::default()));
    drop(stdin);
    assert!(matches!(reply(&replies), Message::Finished), "the agent answers finish");

    assert!(
        agent.child().try_wait().unwrap().is_none(),
        "the finalizer of the run waits for nextest to exit"
    );
    assert!(
        reaches_eof(read_end.0, EOF_TIMEOUT),
        "the agent holds the descriptors it inherited from the test binary, so nextest never sees the pipes of the test close"
    );
    assert!(
        agent.child().try_wait().unwrap().is_none(),
        "the agent closed the descriptor itself, while it still runs"
    );

    parent.stop();
    let status = wait_for_exit(agent.child(), EXIT_TIMEOUT);
    assert!(status.success(), "the agent exits cleanly: {status}");

    let recorded = recorded.lock().unwrap();
    let counted = |kind: &str| {
        recorded
            .events
            .iter()
            .filter(|event| event.get("type").and_then(Value::as_str) == Some(kind))
            .count()
    };
    assert_eq!(counted("test"), 1, "{:?}", recorded.paths);
    assert_eq!(counted("test_session_end"), 1, "{:?}", recorded.paths);
}

fn hello(dir: &Path, parent_pid: u32) -> Hello {
    Hello {
        module: "basic-fixture".to_string(),
        crate_name: "basic-fixture".to_string(),
        binary: std::env::current_exe().unwrap().to_string_lossy().to_string(),
        rustc_version: "1.88.0".to_string(),
        library_version: env!("CARGO_PKG_VERSION").to_string(),
        command: "cargo-nextest nextest run".to_string(),
        working_dir: dir.to_string_lossy().to_string(),
        parent_pid: Some(parent_pid),
    }
}

fn test_record() -> TestRecord {
    TestRecord {
        trace_id: 1,
        span_id: 2,
        suite: "integration".to_string(),
        name: "adds".to_string(),
        source_file: None,
        start_line: 1,
        end_line: 2,
        start: 1_700_000_000_000_000_000,
        duration: 1_000_000,
        tags: BTreeMap::from([("test.status".to_string(), "pass".to_string())]),
        error: None,
        outcome: Some(Status::Pass),
    }
}

fn send(stdin: &mut impl Write, message: Message) {
    writeln!(stdin, "{}", message.encode()).unwrap();
    stdin.flush().unwrap();
}

fn read_replies(stdout: std::process::ChildStdout) -> Receiver<Message> {
    let (sender, replies) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { return };
            if let Ok(message) = Message::decode(&line) {
                if sender.send(message).is_err() {
                    return;
                }
            }
        }
    });
    replies
}

fn reply(replies: &Receiver<Message>) -> Message {
    match replies.recv_timeout(REPLY_TIMEOUT) {
        Ok(message) => message,
        Err(RecvTimeoutError::Timeout) => panic!("the agent did not answer within {REPLY_TIMEOUT:?}"),
        Err(RecvTimeoutError::Disconnected) => panic!("the agent exited before it answered"),
    }
}

/// The binary of this test, named as nextest: the agent only joins a run whose
/// parent process is nextest, and nextest names the process from its executable.
fn nextest_parent_command(dir: &Path) -> Command {
    let program = dir.join("cargo-nextest");
    std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let mut command = Command::new(program);
    command
        .args(["--exact", "nextest_parent_child", "--ignored", "--test-threads=1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn agent_command(dir: &Path, url: &str, inherited_fd: libc::c_int) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "agent_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
            "--quiet",
        ])
        .current_dir(dir)
        .env("NEXTEST", "1")
        .env("NEXTEST_EXECUTION_MODE", "process-per-test")
        .env("NEXTEST_RUN_ID", RUN_ID)
        .env("NEXTEST_BINARY_ID", "basic-fixture::integration")
        .env("NEXTEST_TEST_NAME", "adds")
        .env("NEXTEST_WORKSPACE_ROOT", dir)
        .env("DD_API_KEY", "test")
        .env("DD_CIVISIBILITY_AGENTLESS_URL", url)
        .env("DD_CIVISIBILITY_AGENTLESS_ENABLED", "true")
        .env("DD_TEST_READ_CACHE_DIR", dir)
        .env("DD_INSTRUMENTATION_TELEMETRY_ENABLED", "false")
        .env("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", "false")
        .env("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false")
        .env("DD_TEST_MANAGEMENT_ENABLED", "false")
        .env("DD_GIT_REPOSITORY_URL", "https://example.com/example.git")
        .env("DD_GIT_COMMIT_SHA", "0123456789abcdef0123456789abcdef01234567")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: dup2 and fcntl are async-signal-safe, and both descriptors are
    // open in the child until the exec that follows.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(inherited_fd, INHERITED_FD) != INHERITED_FD {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(INHERITED_FD, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

/// A pipe the parent does not hand to the children it starts, so the descriptor
/// only reaches the agent at `INHERITED_FD`.
fn pipe() -> (libc::c_int, libc::c_int) {
    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    for fd in fds {
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
    }
    (fds[0], fds[1])
}

/// Whether the descriptor reports end of file within `timeout`.
fn reaches_eof(fd: libc::c_int, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let ms = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        let mut watched = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut watched, 1, ms) };
        if ready == 0 {
            return false;
        }
        if ready < 0 {
            if interrupted() {
                continue;
            }
            return false;
        }
        let mut byte = 0u8;
        let read = unsafe { libc::read(fd, (&mut byte as *mut u8).cast(), 1) };
        if read == 0 {
            return true;
        }
        if read < 0 && interrupted() {
            continue;
        }
        return false;
    }
}

fn interrupted() -> bool {
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "the agent did not exit within {timeout:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Closes a descriptor when the test ends, even if an assertion fails first.
struct CloseFd(libc::c_int);

impl Drop for CloseFd {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

/// Kills and reaps a process when the test ends, even if an assertion fails first.
struct Process(Option<Child>);

impl Process {
    fn new(child: Child) -> Process {
        Process(Some(child))
    }

    fn child(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }

    fn id(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Removes the state of the run when the test ends, even if an assertion fails first.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("dd-test-agent-{name}-{:x}", new_id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct Recorded {
    paths: Vec<String>,
    events: Vec<Value>,
}

/// Answers every request of the agent, and keeps the events of the run.
fn serve(recorded: &Arc<Mutex<Recorded>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let recorded = Arc::clone(recorded);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let recorded = Arc::clone(&recorded);
            std::thread::spawn(move || handle(stream, &recorded));
        }
    });
    url
}

fn handle(stream: TcpStream, recorded: &Mutex<Recorded>) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut request = line.split_whitespace();
    let method = request.next().unwrap_or_default().to_string();
    let path = request.next().unwrap_or_default().to_string();
    let mut length = 0;
    let mut gzip = false;
    loop {
        line.clear();
        if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("content-encoding") && value.trim() == "gzip" {
                gzip = true;
            }
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    {
        let mut recorded = recorded.lock().unwrap();
        recorded.paths.push(path.clone());
        if path == "/api/v2/citestcycle" {
            if gzip {
                let mut decoded = Vec::new();
                if flate2::read::GzDecoder::new(body.as_slice())
                    .read_to_end(&mut decoded)
                    .is_err()
                {
                    return;
                }
                body = decoded;
            }
            if let Ok(payload) = rmp_serde::from_slice::<Value>(&body) {
                if let Some(Value::Array(events)) = payload.get("events") {
                    recorded.events.extend(events.iter().cloned());
                }
            }
        }
    }
    let reply = if method == "HEAD" {
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    } else {
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
    };
    let _ = reader.into_inner().write_all(reply.as_bytes());
}
