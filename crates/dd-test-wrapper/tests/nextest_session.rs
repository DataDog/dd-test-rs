// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Multi-process integration tests for `cargo nextest` session coordination:
//! shared ATR total retry budget, shared EFD faulty-session protection, and
//! consistent workspace `service` across packages.

#![cfg(unix)]

use dd_test_agent::ids::new_id;
use dd_test_core::protocol::{Finish, Hello, Message, Status, TestRecord};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);
const FAKE_NEXTEST_ENV: &str = "DD_TEST_NEXTEST_SESSION_FAKE_NEXTEST";

#[test]
#[ignore]
fn nextest_parent_child() {
    if std::env::var_os(FAKE_NEXTEST_ENV).is_none() {
        return;
    }
    std::thread::sleep(Duration::from_secs(60));
}

#[test]
fn nextest_shares_atr_budget_and_efd_faulty_across_processes() {
    let dir = TempDir::new("nextest-coord");
    let run_id = format!("0123456789abcdef-{:08x}", new_id() as u32);
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let url = serve(&recorded);

    let mut parent = Process::new(
        nextest_parent_command(dir.path())
            .spawn()
            .expect("the fake nextest starts"),
    );
    let parent_pid = parent.id();

    let total_processes = 35usize;
    let atr_contenders = 10usize;
    let atr_budget = 3u32;
    let barrier = Arc::new(Barrier::new(total_processes));
    let efd_faulty_count = Arc::new(AtomicUsize::new(0));
    let atr_admitted_count = Arc::new(AtomicU32::new(0));
    let children: Arc<Mutex<Vec<Process>>> = Arc::new(Mutex::new(Vec::new()));

    std::thread::scope(|scope| {
        for idx in 0..total_processes {
            let dir_path = dir.path().to_path_buf();
            let url = url.clone();
            let run_id = run_id.clone();
            let barrier = Arc::clone(&barrier);
            let efd_faulty_count = Arc::clone(&efd_faulty_count);
            let atr_admitted_count = Arc::clone(&atr_admitted_count);
            let children = Arc::clone(&children);
            scope.spawn(move || {
                let test_name = format!("new_{idx}");
                let mut child = agent_command(&dir_path, &dir_path, &url, &run_id, "pkg", &test_name, true)
                    .spawn()
                    .expect("agent starts");
                let mut stdin = child.stdin.take().unwrap();
                let replies = read_replies(child.stdout.take().unwrap());

                send(&mut stdin, Message::Hello(hello(&dir_path, "pkg", parent_pid)));
                let bootstrap = match reply(&replies) {
                    Message::Bootstrap(b) => b,
                    other => panic!("expected bootstrap, got {other:?}"),
                };
                assert!(bootstrap.shared_session, "nextest agent must join shared session");

                barrier.wait();

                send(
                    &mut stdin,
                    Message::EfdCheck {
                        total: 1,
                        new: 1,
                        threshold: 30.0,
                    },
                );
                let faulty = match reply(&replies) {
                    Message::EfdChecked { faulty: Some(faulty) } => faulty,
                    other => panic!("expected EfdChecked(Some(_)), got {other:?}"),
                };
                if faulty {
                    efd_faulty_count.fetch_add(1, Ordering::SeqCst);
                }

                if idx < atr_contenders {
                    send(&mut stdin, Message::AtrAdmit { budget: atr_budget });
                    match reply(&replies) {
                        Message::AtrAdmitted { admitted: Some(true) } => {
                            atr_admitted_count.fetch_add(1, Ordering::SeqCst);
                        }
                        Message::AtrAdmitted { admitted: Some(false) } => {}
                        other => panic!("expected AtrAdmitted(Some(_)), got {other:?}"),
                    }
                }

                send(&mut stdin, Message::Test(test_record(&test_name)));
                send(&mut stdin, Message::Finish(Finish { efd_faulty: faulty }));
                drop(stdin);
                assert!(matches!(reply(&replies), Message::Finished));
                children.lock().unwrap().push(Process::new(child));
            });
        }
    });

    assert_eq!(
        efd_faulty_count.load(Ordering::SeqCst),
        total_processes - 30,
        "processes 31..35 must observe faulty session"
    );
    assert_eq!(
        atr_admitted_count.load(Ordering::SeqCst),
        atr_budget,
        "exactly atr_budget processes must be admitted across the session"
    );

    parent.stop();
    let mut children = children.lock().unwrap();
    for child in children.iter_mut() {
        let status = wait_for_exit(child.child(), EXIT_TIMEOUT);
        assert!(status.success(), "agent exited with {status}");
    }

    let recorded = recorded.lock().unwrap();
    let sessions: Vec<&Value> = recorded
        .events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("test_session_end"))
        .collect();
    assert_eq!(sessions.len(), 1, "one session event for the run");
    assert_eq!(
        sessions[0]["content"]["meta"]["test.early_flake.abort_reason"].as_str(),
        Some("faulty"),
        "finalizer must report faulty session abort reason"
    );
}

#[test]
fn nextest_workspace_packages_share_session_service_without_git_or_dd_service() {
    let dir = TempDir::new("nextest-svc");
    let workspace = dir.path().join("my-nextest-workspace");
    let pkg_a = workspace.join("pkg-alpha");
    let pkg_b = workspace.join("pkg-beta");
    std::fs::create_dir_all(&pkg_a).unwrap();
    std::fs::create_dir_all(&pkg_b).unwrap();

    let run_id = format!("fedcba9876543210-{:08x}", new_id() as u32);
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let url = serve(&recorded);

    let mut parent = Process::new(
        nextest_parent_command(dir.path())
            .spawn()
            .expect("the fake nextest starts"),
    );
    let parent_pid = parent.id();

    let mut agents = Vec::new();
    for (module, pkg_dir, test_name) in [("pkg-alpha", &pkg_a, "one"), ("pkg-beta", &pkg_b, "two")] {
        let mut child = agent_command(dir.path(), &workspace, &url, &run_id, module, test_name, false)
            .current_dir(pkg_dir)
            .spawn()
            .expect("agent starts");
        let mut stdin = child.stdin.take().unwrap();
        let replies = read_replies(child.stdout.take().unwrap());

        send(&mut stdin, Message::Hello(hello(pkg_dir, module, parent_pid)));
        assert!(matches!(reply(&replies), Message::Bootstrap(_)));
        send(&mut stdin, Message::Test(test_record(test_name)));
        send(&mut stdin, Message::Finish(Finish::default()));
        drop(stdin);
        assert!(matches!(reply(&replies), Message::Finished));
        agents.push(Process::new(child));
    }

    parent.stop();
    for agent in &mut agents {
        let status = wait_for_exit(agent.child(), EXIT_TIMEOUT);
        assert!(status.success(), "agent exited with {status}");
    }

    let recorded = recorded.lock().unwrap();
    assert!(!recorded.events.is_empty());
    let has_session = recorded
        .events
        .iter()
        .any(|e| e.get("type").and_then(Value::as_str) == Some("test_session_end"));
    assert!(has_session, "session event must be emitted");
    for event in &recorded.events {
        assert_eq!(
            event["content"]["service"].as_str(),
            Some("my-nextest-workspace"),
            "every event must carry the workspace service: {event}"
        );
    }
}

fn hello(dir: &Path, module: &str, parent_pid: u32) -> Hello {
    Hello {
        module: module.to_string(),
        crate_name: module.replace('-', "_"),
        binary: std::env::current_exe().unwrap().to_string_lossy().to_string(),
        rustc_version: "1.88.0".to_string(),
        library_version: env!("CARGO_PKG_VERSION").to_string(),
        command: "cargo-nextest nextest run".to_string(),
        working_dir: dir.to_string_lossy().to_string(),
        parent_pid: Some(parent_pid),
    }
}

fn test_record(name: &str) -> TestRecord {
    TestRecord {
        trace_id: new_id(),
        span_id: new_id(),
        suite: "integration".to_string(),
        name: name.to_string(),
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

fn nextest_parent_command(dir: &Path) -> Command {
    let program = dir.join("cargo-nextest");
    std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let mut command = Command::new(program);
    command
        .args(["--exact", "nextest_parent_child", "--ignored", "--test-threads=1"])
        .env(FAKE_NEXTEST_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn agent_command(
    cache_dir: &Path,
    workspace_dir: &Path,
    url: &str,
    run_id: &str,
    module: &str,
    test_name: &str,
    with_git: bool,
) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dd-test-wrapper"));
    command
        .arg("agent")
        .current_dir(workspace_dir)
        .env("NEXTEST", "1")
        .env("NEXTEST_EXECUTION_MODE", "process-per-test")
        .env("NEXTEST_RUN_ID", run_id)
        .env("NEXTEST_BINARY_ID", format!("{module}::integration"))
        .env("NEXTEST_TEST_NAME", test_name)
        .env("NEXTEST_WORKSPACE_ROOT", workspace_dir)
        .env("DD_API_KEY", "test")
        .env("DD_CIVISIBILITY_AGENTLESS_URL", url)
        .env("DD_CIVISIBILITY_AGENTLESS_ENABLED", "true")
        .env("DD_TEST_READ_CACHE_DIR", cache_dir)
        .env("DD_INSTRUMENTATION_TELEMETRY_ENABLED", "false")
        .env("DD_TEST_MANAGEMENT_ENABLED", "false")
        .env_remove("DD_SERVICE")
        .env_remove("DD_GIT_REPOSITORY_URL")
        .env("GIT_CEILING_DIRECTORIES", cache_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if with_git {
        command
            .env("DD_GIT_REPOSITORY_URL", "https://example.com/example.git")
            .env("DD_GIT_COMMIT_SHA", "0123456789abcdef0123456789abcdef01234567");
    }
    command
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

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("dd-test-{name}-{:x}", new_id()));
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
    events: Vec<Value>,
}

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

fn handle(mut stream: TcpStream, recorded: &Arc<Mutex<Recorded>>) {
    let Some((path, headers, body)) = read_request(&mut stream) else {
        return;
    };
    let body = if headers
        .get("content-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("gzip"))
    {
        let mut decoder = flate2::read::GzDecoder::new(body.as_slice());
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).unwrap();
        out
    } else {
        body
    };
    let response = match path.as_str() {
        "/api/v2/libraries/tests/services/setting" => {
            r#"{"data":{"attributes":{"flaky_test_retries_enabled":true,"known_tests_enabled":true,"early_flake_detection":{"enabled":true,"faulty_session_threshold":30,"slow_test_retries":{"5s":3}}}}}"#
                .to_string()
        }
        "/api/v2/ci/libraries/tests" => {
            r#"{"data":{"attributes":{"tests":{"pkg":{"integration":["known"]}}}}}"#.to_string()
        }
        "/api/v2/citestcycle" => {
            let payload: Value = rmp_serde::from_slice(&body).unwrap();
            if let Some(events) = payload["events"].as_array() {
                recorded.lock().unwrap().events.extend(events.iter().cloned());
            }
            "{}".to_string()
        }
        _ => "{}".to_string(),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
        response.len()
    );
}

fn read_request(stream: &mut TcpStream) -> Option<(String, BTreeMap<String, String>, Vec<u8>)> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let path = line.split_whitespace().nth(1)?.to_string();
    let mut headers = BTreeMap::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some((path, headers, body))
}
