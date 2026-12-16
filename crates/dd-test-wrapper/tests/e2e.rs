// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Builds and runs `fixtures/basic` through the wrapper against a fake intake.
//! `DD_TEST_E2E_TOOLCHAIN` selects the toolchain that builds the fixture, and so the harness.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SETTINGS: &str = r#"{"data":{"attributes":{"flaky_test_retries_enabled":true,"known_tests_enabled":true,
"early_flake_detection":{"enabled":true,"slow_test_retries":{"5s":3},"faulty_session_threshold":30},
"test_management":{"enabled":true,"attempt_to_fix_retries":2}}}}"#;

const KNOWN_TESTS: &str = r#"{"data":{"attributes":{"tests":{"basic-fixture":{
"basic::tests":["ignored","passes","returns_ok","panics","panics_with_message","flaky_once"],
"integration":["adds","fails"]}}}}}"#;

const TEST_MANAGEMENT: &str = r#"{"data":{"attributes":{"modules":{"basic-fixture":{"suites":{
"integration":{"tests":{"fails":{"properties":{"quarantined":true}}}},
"basic::tests":{"tests":{"passes":{"properties":{"disabled":true}}}}}}}}}}"#;

const ATTEMPT_TO_FIX: &str = r#"{"data":{"attributes":{"modules":{"basic-fixture":{"suites":{
"basic::tests":{"tests":{"process_global_state":{"properties":{"attempt_to_fix":true}}}}}}}}}}"#;

/// The variables that identify a CI provider, removed so that runs in CI report like local runs.
const CI_PROVIDER_VARS: &[&str] = &[
    "APPVEYOR",
    "TF_BUILD",
    "BITBUCKET_COMMIT",
    "BUDDY",
    "BUILDKITE",
    "CIRCLECI",
    "GITHUB_SHA",
    "GITLAB_CI",
    "JENKINS_URL",
    "TEAMCITY_VERSION",
    "TRAVIS",
    "BITRISE_BUILD_SLUG",
    "CF_BUILD_ID",
    "CODEBUILD_INITIATOR",
    "DRONE",
];

#[derive(Default)]
struct Recorded {
    upload_delay: Duration,
    test_management: Option<&'static str>,
    connections: AtomicUsize,
    paths: Vec<String>,
    settings_requests: Vec<Value>,
    events: Vec<Value>,
    session_names: Vec<String>,
    telemetry: Vec<Value>,
}

fn serve(listener: TcpListener, recorded: Arc<Mutex<Recorded>>) {
    for stream in listener.incoming().flatten() {
        recorded.lock().unwrap().connections.fetch_add(1, Ordering::Relaxed);
        let recorded = Arc::clone(&recorded);
        std::thread::spawn(move || handle(stream, &recorded));
    }
}

fn fake_intake(intake: Recorded) -> (String, Arc<Mutex<Recorded>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(intake));
    let server_state = Arc::clone(&recorded);
    std::thread::spawn(move || serve(listener, server_state));
    (url, recorded)
}

fn handle(stream: TcpStream, recorded: &Mutex<Recorded>) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut length = 0;
    let mut gzip = false;
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            } else if name.eq_ignore_ascii_case("content-encoding") && value.trim() == "gzip" {
                gzip = true;
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    if gzip {
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(body.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        body = decoded;
    }
    if path == "/api/v2/citestcycle" {
        let delay = recorded.lock().unwrap().upload_delay;
        std::thread::sleep(delay);
    }

    let response = match path.as_str() {
        "/api/v2/libraries/tests/services/setting" => SETTINGS,
        "/api/v2/ci/libraries/tests" => KNOWN_TESTS,
        "/api/v2/test/libraries/test-management/tests" => {
            recorded.lock().unwrap().test_management.unwrap_or(TEST_MANAGEMENT)
        }
        _ => "{}",
    };
    {
        let mut recorded = recorded.lock().unwrap();
        recorded.paths.push(path.clone());
        if path == "/api/v2/libraries/tests/services/setting" {
            recorded.settings_requests.push(serde_json::from_slice(&body).unwrap());
        }
        if path == "/api/v2/apmtelemetry" {
            recorded.telemetry.push(serde_json::from_slice(&body).unwrap());
        }
        if path == "/api/v2/citestcycle" {
            let payload: Value = rmp_serde::from_slice(&body).unwrap();
            if let Some(name) = payload
                .pointer("/metadata/test/test_session.name")
                .and_then(Value::as_str)
            {
                recorded.session_names.push(name.to_string());
            }
            if let Some(Value::Array(events)) = payload.get("events") {
                recorded.events.extend(events.iter().cloned());
            }
        }
    }
    let mut stream = reader.into_inner();
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
        response.len()
    );
    stream.write_all(reply.as_bytes()).unwrap();
}

fn meta<'a>(event: &'a Value, key: &str) -> &'a str {
    event
        .pointer(&format!("/content/meta/{key}"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn tests_named<'a>(events: &'a [Value], suite: &str, name: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("test"))
        .filter(|e| meta(e, "test.suite") == suite && meta(e, "test.name") == name)
        .collect()
}

struct Run {
    output: std::process::Output,
    recorded: Arc<Mutex<Recorded>>,
    read_cache: PathBuf,
}

fn run_fixture(args: &[&str], env: &[(&str, &str)]) -> Run {
    run_fixture_with_upload_delay(args, env, Duration::ZERO)
}

/// Cargo runs the fixture, with the toolchain `DD_TEST_E2E_TOOLCHAIN` selects.
fn cargo() -> Command {
    match std::env::var("DD_TEST_E2E_TOOLCHAIN") {
        Ok(toolchain) => {
            let mut command = Command::new("cargo");
            command.arg(format!("+{toolchain}"));
            command
        }
        Err(_) => Command::new(env!("CARGO")),
    }
}

fn run_fixture_with_upload_delay(args: &[&str], env: &[(&str, &str)], upload_delay: Duration) -> Run {
    run_fixture_against(
        Recorded {
            upload_delay,
            ..Recorded::default()
        },
        args,
        env,
    )
}

fn run_fixture_against(intake: Recorded, args: &[&str], env: &[(&str, &str)]) -> Run {
    let (mut command, read_cache, recorded) = fixture_command(intake, args, env);
    let output = command.output().unwrap();
    Run {
        output,
        recorded,
        read_cache,
    }
}

/// Runs the fixture and fails when it outlives `deadline`.
#[cfg(unix)]
fn run_fixture_within(intake: Recorded, args: &[&str], env: &[(&str, &str)], deadline: Duration) -> Run {
    let (mut command, read_cache, recorded) = fixture_command(intake, args, env);
    let stdout = fresh_path("fixture-stdout");
    let stderr = fresh_path("fixture-stderr");
    command
        .stdout(Stdio::from(std::fs::File::create(&stdout).unwrap()))
        .stderr(Stdio::from(std::fs::File::create(&stderr).unwrap()));
    let mut child = command.spawn().unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "the run did not finish within {deadline:?}:\n{}{}",
                String::from_utf8_lossy(&std::fs::read(&stdout).unwrap_or_default()),
                String::from_utf8_lossy(&std::fs::read(&stderr).unwrap_or_default())
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Run {
        output: std::process::Output {
            status,
            stdout: std::fs::read(&stdout).unwrap_or_default(),
            stderr: std::fs::read(&stderr).unwrap_or_default(),
        },
        recorded,
        read_cache,
    }
}

fn fixture_command(intake: Recorded, args: &[&str], env: &[(&str, &str)]) -> (Command, PathBuf, Arc<Mutex<Recorded>>) {
    let dir = fixture_root().join("fixtures/basic");
    command_in(&dir, intake, args, env)
}

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Cargo runs in `dir`, through the wrapper, and reports to a fake intake of its own.
fn command_in(
    dir: &Path,
    intake: Recorded,
    args: &[&str],
    env: &[(&str, &str)],
) -> (Command, PathBuf, Arc<Mutex<Recorded>>) {
    let (url, recorded) = fake_intake(intake);

    let root = fixture_root();
    let read_cache = root.join(format!("target/e2e/read-cache/{}", url.rsplit(':').next().unwrap()));
    let _ = std::fs::remove_dir_all(&read_cache);
    let mut command = cargo();
    for var in CI_PROVIDER_VARS {
        command.env_remove(var);
    }
    command
        .args(args)
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", root.join("target/e2e"))
        .env("RUSTC_WORKSPACE_WRAPPER", env!("CARGO_BIN_EXE_dd-test-wrapper"))
        .env("DD_CIVISIBILITY_AGENTLESS_URL", &url)
        .env("DD_API_KEY", "test")
        .env("DD_TEST_READ_CACHE_DIR", &read_cache)
        // Telemetry is what the code owner tests read, so the environment of the
        // developer who runs them cannot turn it off or send it elsewhere.
        .env("DD_INSTRUMENTATION_TELEMETRY_ENABLED", "1")
        .env_remove("DD_INSTRUMENTATION_TELEMETRY_URL")
        .env("DD_GIT_REPOSITORY_URL", "https://github.com/DataDog/dd-test-rs.git")
        .env("DD_GIT_COMMIT_SHA", "0123456789abcdef0123456789abcdef01234567")
        .env_remove("RUSTC_WRAPPER")
        // The fixture proves a retry does not see a variable the run did not set.
        .env_remove("DD_TEST_E2E_ENV_ADDED")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    (command, read_cache, recorded)
}

fn events_of<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some(kind))
        .collect()
}

/// A file at a path only this run uses, removed when it goes away.
struct FreshPath(PathBuf);

impl std::ops::Deref for FreshPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for FreshPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for FreshPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A file at a path only this run uses, without the lines a previous run left.
fn fresh_path(name: &str) -> FreshPath {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e/files")
        .join(format!(
            "{name}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    let _ = std::fs::remove_file(&path);
    FreshPath(path)
}

/// Builds the fixture the way a run does, so a run with a deadline does not spend it compiling
/// or waiting for the build lock. Returns the test binary the retries run.
#[cfg(unix)]
fn build_fixture() -> PathBuf {
    let (mut command, _, _) = fixture_command(
        Recorded::default(),
        &["test", "--lib", "--no-run", "--message-format=json"],
        &[],
    );
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "the fixture builds: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut binaries: Vec<PathBuf> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|message| message.get("executable").and_then(Value::as_str).map(PathBuf::from))
        .collect();
    assert_eq!(binaries.len(), 1, "the build names the test binary");
    binaries.pop().unwrap()
}

/// Runs the fixture's test binary as a retry process, and fails when it outlives `deadline`.
#[cfg(unix)]
fn run_retry_worker_within(
    binary: &Path,
    test: &str,
    env: &[(&str, &str)],
    deadline: Duration,
) -> std::process::Output {
    let stdout = fresh_path("worker-stdout");
    let stderr = fresh_path("worker-stderr");
    let mut child = Command::new(binary)
        .args(["--ignored", "--exact", test])
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::fs::File::create(&stdout).unwrap()))
        .stderr(Stdio::from(std::fs::File::create(&stderr).unwrap()))
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "the retry process did not finish within {deadline:?}:\n{}{}",
                String::from_utf8_lossy(&std::fs::read(&stdout).unwrap_or_default()),
                String::from_utf8_lossy(&std::fs::read(&stderr).unwrap_or_default())
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    std::process::Output {
        status,
        stdout: std::fs::read(&stdout).unwrap_or_default(),
        stderr: std::fs::read(&stderr).unwrap_or_default(),
    }
}

/// The file whose creation stops the grandchild a retried test leaves running.
///
/// Creating it when the test ends lets the grandchild stop without anyone signalling a pid,
/// which would hit another process once this one is gone. The path goes away with the guard, so
/// a run whose grandchild never started leaves no file behind.
struct StopFile(FreshPath);

impl StopFile {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StopFile {
    fn drop(&mut self) {
        let _ = std::fs::write(self.path(), "");
    }
}

fn stop_file(name: &str) -> StopFile {
    StopFile(fresh_path(name))
}

/// Runs the ignored tests of the fixture's lib target that the arguments select.
fn run_ignored(test: &str, arguments: &[&str], env: &[(&str, &str)]) -> Run {
    let mut args = vec!["test", "--quiet", "--lib", "--", "--ignored", "--exact", test];
    args.extend_from_slice(arguments);
    run_fixture(&args, env)
}

/// The lines the fixture wrote for `test`, as the fields each one holds.
fn logged(path: &Path, test: &str) -> Vec<Vec<(String, String)>> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            (fields.next()? == test).then(|| {
                fields
                    .map(|field| {
                        let (key, value) = field.split_once('=').unwrap_or((field, ""));
                        (key.to_string(), value.to_string())
                    })
                    .collect()
            })
        })
        .collect()
}

/// The value of a field of a line the fixture wrote, or "" when it has none.
fn field<'a>(line: &'a [(String, String)], key: &str) -> &'a str {
    line.iter()
        .find(|(name, _)| name == key)
        .map_or("", |(_, value)| value.as_str())
}

#[test]
fn binaries_built_with_reporting_off_report_when_it_is_on() {
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/e2e-reporting-off");
    let _ = std::fs::remove_dir_all(&target_dir);
    let target_dir = target_dir.to_str().unwrap();
    let args = ["test", "--quiet", "--test", "integration"];
    let off = run_fixture(
        &args,
        &[("CARGO_TARGET_DIR", target_dir), ("DD_CIVISIBILITY_ENABLED", "false")],
    );
    assert!(
        !off.output.status.success(),
        "the quarantined failure fails without Datadog"
    );
    assert!(off.recorded.lock().unwrap().paths.is_empty());

    let on = run_fixture(&args, &[("CARGO_TARGET_DIR", target_dir)]);
    assert!(
        on.output.status.success(),
        "{}",
        String::from_utf8_lossy(&on.output.stderr)
    );
    let recorded = on.recorded.lock().unwrap();
    assert_eq!(events_of(&recorded.events, "test_session_end").len(), 1);
}

#[test]
fn an_empty_test_management_response_disables_test_management() {
    let run = run_fixture_against(
        Recorded {
            test_management: Some(r#"{"data":{"attributes":{"modules":{}}}}"#),
            ..Recorded::default()
        },
        &["test", "--quiet", "--test", "integration", "--", "--exact", "adds"],
        &[],
    );
    assert!(run.output.status.success());
    let recorded = run.recorded.lock().unwrap();
    let sessions = events_of(&recorded.events, "test_session_end");
    assert_eq!(sessions.len(), 1);
    assert_eq!(meta(sessions[0], "test.test_management.enabled"), "");
}

#[test]
fn binaries_without_matching_tests_are_not_reported() {
    let run = run_fixture(&["test", "--quiet", "--", "--exact", "adds"], &[]);
    assert!(run.output.status.success());
    let recorded = run.recorded.lock().unwrap();
    let events = &recorded.events;
    let tests: Vec<_> = events_of(events, "test").iter().map(|t| meta(t, "test.name")).collect();
    assert_eq!(tests, ["adds"]);
    assert_eq!(events_of(events, "test_session_end").len(), 1);
    assert_eq!(events_of(events, "test_module_end").len(), 1);
}

#[test]
fn names_resources_like_other_libraries() {
    let run = run_fixture(
        &["test", "--quiet", "--test", "integration", "--", "--exact", "adds"],
        &[],
    );
    assert!(run.output.status.success());
    let recorded = run.recorded.lock().unwrap();
    let resources = |kind| -> Vec<&str> {
        events_of(&recorded.events, kind)
            .iter()
            .map(|e| e.pointer("/content/resource").and_then(Value::as_str).unwrap_or(""))
            .collect()
    };
    assert_eq!(resources("test"), ["integration.adds"]);
    assert_eq!(resources("test_suite_end"), ["libtest.test_suite.integration"]);
    assert_eq!(resources("test_module_end"), ["libtest.test_module.basic-fixture"]);
    assert!(resources("test_session_end")[0].starts_with("libtest.test_session.cargo test"));
}

#[test]
fn dd_test_module_overrides_the_cargo_package() {
    let run = run_fixture(
        &["test", "--quiet", "--test", "integration", "--", "--exact", "adds"],
        &[("DD_TEST_MODULE", "custom-module")],
    );
    assert!(run.output.status.success());
    let recorded = run.recorded.lock().unwrap();
    for kind in ["test", "test_module_end"] {
        let events = events_of(&recorded.events, kind);
        assert!(!events.is_empty());
        for event in events {
            assert_eq!(meta(event, "test.module"), "custom-module");
        }
    }
}

#[test]
fn adds_dd_tags_to_events_and_custom_configurations_to_requests() {
    let run = run_fixture(
        &["test", "--quiet", "--test", "integration"],
        &[("DD_TAGS", "team:ci,test.configuration.gpu:a100")],
    );
    assert!(run.output.status.success());
    let recorded = run.recorded.lock().unwrap();
    let configurations = &recorded.settings_requests[0]["data"]["attributes"]["configurations"];
    assert_eq!(configurations["custom"], serde_json::json!({ "gpu": "a100" }));
    assert_eq!(configurations["runtime.name"], "rustc");
    for kind in ["test", "test_suite_end", "test_module_end", "test_session_end"] {
        let events = events_of(&recorded.events, kind);
        assert!(!events.is_empty(), "{kind}");
        for event in events {
            assert_eq!(meta(event, "team"), "ci", "{kind}");
            assert_eq!(meta(event, "test.configuration.gpu"), "a100", "{kind}");
        }
    }
}

#[test]
fn results_survive_the_test_binary_exiting() {
    let run = run_fixture_with_upload_delay(
        &["test", "--quiet", "--test", "exits", "--", "--test-threads=1"],
        &[
            ("BASIC_EXIT", "1"),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
        ],
        Duration::from_secs(2),
    );
    assert!(run.output.status.success());
    assert!(
        run.recorded.lock().unwrap().events.is_empty(),
        "the agent releases cargo's stderr before it uploads"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while events_of(&run.recorded.lock().unwrap().events, "test_session_end").is_empty() {
        assert!(
            Instant::now() < deadline,
            "the agent reports the session after the test binary exits"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let recorded = run.recorded.lock().unwrap();
    let events = &recorded.events;
    assert_eq!(tests_named(events, "exits", "a_reported_before_exit").len(), 1);
    assert!(tests_named(events, "exits", "c_never_runs_after_exit").is_empty());
    let sessions = events_of(events, "test_session_end");
    assert_eq!(sessions.len(), 1);
    assert_eq!(meta(sessions[0], "test.status"), "fail");
    assert_eq!(
        meta(sessions[0], "error.message"),
        "The test binary exited before reporting all results"
    );
    assert_eq!(events_of(events, "test_suite_end").len(), 1);
}

#[test]
fn ensure_time_disables_retries_and_report_time_keeps_them() {
    let args = |time: &'static str| {
        [
            "test",
            "--quiet",
            "--lib",
            "--",
            "-Zunstable-options",
            time,
            "--exact",
            "tests::flaky_once",
            "tests::nested::deep",
        ]
    };
    let ensure_counter = fresh_path("ensure-time-counter");
    let report_counter = fresh_path("report-time-counter");

    let ensure = run_fixture(
        &args("--ensure-time"),
        &[
            ("RUSTC_BOOTSTRAP", "1"),
            ("BASIC_FLAKY_COUNTER", ensure_counter.to_str().unwrap()),
        ],
    );
    let stderr = String::from_utf8_lossy(&ensure.output.stderr);
    assert!(!ensure.output.status.success(), "the flaky failure is not retried");
    assert!(
        stderr.contains("--ensure-time is set, so each test runs once, without retries"),
        "{stderr}"
    );
    let recorded = ensure.recorded.lock().unwrap();
    assert_eq!(tests_named(&recorded.events, "basic::tests", "flaky_once").len(), 1);
    assert_eq!(tests_named(&recorded.events, "basic::tests::nested", "deep").len(), 1);

    let report = run_fixture(
        &args("--report-time"),
        &[
            ("RUSTC_BOOTSTRAP", "1"),
            ("BASIC_FLAKY_COUNTER", report_counter.to_str().unwrap()),
        ],
    );
    let stderr = String::from_utf8_lossy(&report.output.stderr);
    assert!(report.output.status.success(), "{stderr}");
    assert!(
        stderr.contains("--report-time reports the total time of all executions"),
        "{stderr}"
    );
    let recorded = report.recorded.lock().unwrap();
    assert_eq!(tests_named(&recorded.events, "basic::tests", "flaky_once").len(), 2);
    assert_eq!(tests_named(&recorded.events, "basic::tests::nested", "deep").len(), 3);
}

#[test]
fn retries_run_in_a_new_process_with_fresh_state() {
    let log = fresh_path("fresh-state-auto-test-retries");
    let run = run_ignored(
        "tests::process_global_state",
        &["tests::process_probe"],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("BASIC_FAIL_FIRST", "1"),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(run.output.status.success(), "{stderr}");

    let probe = logged(&log, "tests::process_probe");
    assert_eq!(probe.len(), 1, "the probe runs once");
    let executions = logged(&log, "tests::process_global_state");
    assert_eq!(executions.len(), 2, "the failed execution and its retry");
    assert_eq!(
        field(&probe[0], "pid"),
        field(&executions[0], "pid"),
        "the first execution runs in the test process"
    );
    assert_ne!(
        field(&executions[1], "pid"),
        field(&executions[0], "pid"),
        "the retry runs in a new process"
    );
    for execution in &executions {
        assert_eq!(
            field(execution, "once"),
            field(execution, "pid"),
            "the retry starts with an uninitialised OnceLock"
        );
        assert_eq!(
            field(execution, "thread"),
            "tests::process_global_state",
            "the body runs on a thread named like the test"
        );
    }

    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(&recorded.events, "basic::tests", "process_global_state");
    assert_eq!(events.len(), 2);
    assert_eq!(meta(events[0], "test.status"), "fail");
    assert_eq!(meta(events[0], "error.type"), "panic");
    assert_eq!(meta(events[0], "error.message"), "fails the first 1 executions");
    assert_eq!(meta(events[0], "test.failure_suppression_reason"), "auto_test_retry");
    assert_eq!(meta(events[1], "test.status"), "pass");
    assert_eq!(meta(events[1], "test.is_retry"), "true");
    assert_eq!(meta(events[1], "test.retry_reason"), "auto_test_retry");
    assert_eq!(meta(events[1], "test.final_status"), "pass");
    let sessions = events_of(&recorded.events, "test_session_end");
    assert_eq!(sessions.len(), 1, "one session for the run");
    assert_eq!(meta(sessions[0], "test.status"), "pass");
}

#[test]
fn early_flake_detection_retries_run_in_a_new_process() {
    let log = fresh_path("fresh-state-early-flake-detection");
    let run = run_ignored(
        "tests::process_global_state",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("BASIC_FAIL_FIRST", "1"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", "false"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(run.output.status.success(), "{stderr}");

    let executions = logged(&log, "tests::process_global_state");
    assert_eq!(
        executions.len(),
        2,
        "early flake detection stops after a pass and a failure"
    );
    assert_ne!(
        field(&executions[1], "pid"),
        field(&executions[0], "pid"),
        "the retry runs in a new process"
    );
    for execution in &executions {
        assert_eq!(field(execution, "once"), field(execution, "pid"));
        assert_eq!(field(execution, "thread"), "tests::process_global_state");
    }

    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(&recorded.events, "basic::tests", "process_global_state");
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| meta(e, "test.is_new") == "true"));
    assert_eq!(
        meta(events[0], "test.failure_suppression_reason"),
        "early_flake_detection"
    );
    assert_eq!(meta(events[1], "test.status"), "pass");
    assert_eq!(meta(events[1], "test.retry_reason"), "early_flake_detection");
    assert_eq!(meta(events[1], "test.final_status"), "pass");
}

#[test]
fn attempt_to_fix_retries_run_in_a_new_process() {
    let log = fresh_path("fresh-state-attempt-to-fix");
    let run = run_fixture_against(
        Recorded {
            test_management: Some(ATTEMPT_TO_FIX),
            ..Recorded::default()
        },
        &[
            "test",
            "--quiet",
            "--lib",
            "--",
            "--ignored",
            "--exact",
            "tests::process_global_state",
        ],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("BASIC_FAIL_FIRST", "0"),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(run.output.status.success(), "{stderr}");

    let executions = logged(&log, "tests::process_global_state");
    assert_eq!(executions.len(), 3, "attempt to fix retries a passing test twice");
    let mut pids: Vec<&str> = executions.iter().map(|e| field(e, "pid")).collect();
    pids.sort_unstable();
    pids.dedup();
    assert_eq!(pids.len(), 3, "every execution runs in its own process");
    for execution in &executions {
        assert_eq!(field(execution, "once"), field(execution, "pid"));
        assert_eq!(field(execution, "thread"), "tests::process_global_state");
    }

    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(&recorded.events, "basic::tests", "process_global_state");
    assert_eq!(events.len(), 3);
    for event in &events {
        assert_eq!(meta(event, "test.status"), "pass");
        assert_eq!(meta(event, "test.test_management.is_attempt_to_fix"), "true");
    }
    for event in &events[1..] {
        assert_eq!(meta(event, "test.is_retry"), "true");
        assert_eq!(meta(event, "test.retry_reason"), "attempt_to_fix");
    }
    assert_eq!(meta(events[0], "test.final_status"), "", "the last execution is final");
    assert_eq!(meta(events[2], "test.final_status"), "pass");
    assert_eq!(meta(events[2], "test.test_management.attempt_to_fix_passed"), "true");
}

#[test]
fn a_retried_test_starts_another_test_binary_without_a_new_session() {
    let log = fresh_path("starts-another-test-binary");
    let run = run_ignored(
        "tests::spawns_its_own_binary",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(run.output.status.success(), "{stderr}");

    let executions = logged(&log, "tests::spawns_its_own_binary");
    assert_eq!(executions.len(), 2);
    for execution in &executions {
        assert_eq!(field(execution, "child"), "Some(0)", "the other process ends cleanly");
        assert_eq!(field(execution, "listed"), "true", "the other process lists the tests");
    }

    let recorded = run.recorded.lock().unwrap();
    assert_eq!(
        events_of(&recorded.events, "test_session_end").len(),
        1,
        "the other process reports no session"
    );
    assert_eq!(events_of(&recorded.events, "test_module_end").len(), 1);
    let events = tests_named(&recorded.events, "basic::tests", "spawns_its_own_binary");
    assert_eq!(events.len(), 2);
    assert_eq!(meta(events[1], "test.status"), "pass");
    assert_eq!(meta(events[1], "test.retry_reason"), "auto_test_retry");
}

#[test]
fn a_retry_starts_with_the_environment_of_the_run() {
    let log = fresh_path("retry-environment-restored");
    let run = run_ignored(
        "tests::retry_starts_with_the_environment_of_the_run",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("DD_TEST_E2E_ENV_KEEP", "original"),
            ("DD_TEST_E2E_ENV_REMOVE", "present"),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(
        run.output.status.success(),
        "the retry sees the environment the run started with: {stderr}"
    );
    let executions = logged(&log, "tests::retry_starts_with_the_environment_of_the_run");
    assert_eq!(executions.len(), 2, "the failed execution and its retry");
    assert_ne!(
        field(&executions[1], "pid"),
        field(&executions[0], "pid"),
        "the retry runs in a new process"
    );

    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(
        &recorded.events,
        "basic::tests",
        "retry_starts_with_the_environment_of_the_run",
    );
    assert_eq!(events.len(), 2);
    assert_eq!(meta(events[0], "test.status"), "fail");
    assert_eq!(meta(events[1], "test.status"), "pass");
    assert_eq!(meta(events[1], "test.retry_reason"), "auto_test_retry");
}

#[test]
fn retried_tests_keep_the_environment_of_the_run() {
    let log = fresh_path("retry-environment");
    let run = run_ignored(
        "tests::retry_environment",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("BASIC_ENV_PROBE", "probe-value"),
            ("DD_TAGS", "team:ci"),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(run.output.status.success(), "{stderr}");

    let executions = logged(&log, "tests::retry_environment");
    assert_eq!(executions.len(), 2);
    for execution in &executions {
        assert_eq!(
            field(execution, "internal"),
            "none",
            "the variables that describe the retry job are gone"
        );
        assert_eq!(field(execution, "probe"), "probe-value");
        assert_eq!(field(execution, "tags"), "team:ci");
    }

    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(&recorded.events, "basic::tests", "retry_environment");
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(meta(event, "team"), "ci", "the tags of the run reach every execution");
    }
    assert_eq!(meta(events[1], "test.retry_reason"), "auto_test_retry");
}

#[test]
fn should_panic_retries_match_the_expected_message() {
    let log = fresh_path("should-panic-expected");
    let run = run_ignored(
        "tests::panics_as_expected",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", "false"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(run.output.status.success(), "{stderr}");

    let executions = logged(&log, "tests::panics_as_expected");
    assert_eq!(
        executions.len(),
        3,
        "early flake detection runs the new test three times"
    );
    assert_ne!(
        field(&executions[1], "pid"),
        field(&executions[0], "pid"),
        "every execution runs in its own process"
    );

    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(&recorded.events, "basic::tests", "panics_as_expected");
    assert_eq!(events.len(), 3);
    for event in &events {
        assert_eq!(meta(event, "test.status"), "pass");
        assert_eq!(event["content"]["error"], 0);
    }
    for event in &events[1..] {
        assert_eq!(meta(event, "test.retry_reason"), "early_flake_detection");
    }
}

#[test]
fn should_panic_retries_report_what_libtest_reports() {
    let wrong_message = fresh_path("should-panic-wrong-message");
    let run = run_ignored(
        "tests::panics_with_another_message",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", wrong_message.to_str().unwrap()),
            ("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", "false"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(
        !run.output.status.success(),
        "the panic message is not the expected one: {stderr}"
    );
    assert_eq!(logged(&wrong_message, "tests::panics_with_another_message").len(), 3);
    {
        let recorded = run.recorded.lock().unwrap();
        let events = tests_named(&recorded.events, "basic::tests", "panics_with_another_message");
        assert_eq!(events.len(), 3);
        for event in &events {
            assert_eq!(meta(event, "test.status"), "fail");
            assert_eq!(meta(event, "error.type"), "should_panic");
            let message = meta(event, "error.message");
            assert!(message.contains("panic did not contain expected string"), "{message}");
            assert!(message.contains("small boom"), "{message}");
            assert!(message.contains("big boom"), "{message}");
        }
    }

    let without_panic = fresh_path("should-panic-without-panic");
    let run = run_ignored(
        "tests::does_not_panic",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", without_panic.to_str().unwrap()),
            ("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", "false"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(!run.output.status.success(), "the body does not panic: {stderr}");
    assert_eq!(logged(&without_panic, "tests::does_not_panic").len(), 3);
    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(&recorded.events, "basic::tests", "does_not_panic");
    assert_eq!(events.len(), 3);
    for event in &events {
        assert_eq!(meta(event, "test.status"), "fail");
        assert_eq!(meta(event, "error.type"), "should_panic");
        assert_eq!(meta(event, "error.message"), "test did not panic as expected");
    }
}

#[test]
fn a_retry_matches_the_expected_panic_text_past_the_report_limit() {
    let log = fresh_path("should-panic-late-needle");
    let run = run_ignored(
        "tests::panics_with_a_late_needle",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(run.output.status.success(), "{stderr}");

    let executions = logged(&log, "tests::panics_with_a_late_needle");
    assert_eq!(executions.len(), 2, "the execution that did not panic and its retry");
    assert_ne!(
        field(&executions[1], "pid"),
        field(&executions[0], "pid"),
        "the retry runs in a new process"
    );

    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(&recorded.events, "basic::tests", "panics_with_a_late_needle");
    assert_eq!(events.len(), 2);
    assert_eq!(meta(events[0], "test.status"), "fail");
    assert_eq!(meta(events[0], "error.type"), "should_panic");
    assert_eq!(meta(events[1], "test.status"), "pass");
    assert_eq!(meta(events[1], "test.is_retry"), "true");
    assert_eq!(meta(events[1], "test.final_status"), "pass");
}

#[test]
fn should_panic_is_not_satisfied_by_a_retry_that_exits() {
    let log = fresh_path("should-panic-exits");
    let run = run_ignored(
        "tests::exits_instead_of_panicking",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", "false"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(
        !run.output.status.success(),
        "a process that ends without panicking does not satisfy should_panic: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&run.output.stdout);
    assert!(
        stdout.contains("the retry process exited with code 0 before it reported the test's result"),
        "the run explains why the retry failed: {stdout}"
    );
    assert_eq!(logged(&log, "tests::exits_instead_of_panicking").len(), 3);

    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(&recorded.events, "basic::tests", "exits_instead_of_panicking");
    assert_eq!(events.len(), 3);
    assert_eq!(meta(events[0], "error.type"), "should_panic");
    for event in &events {
        assert_eq!(meta(event, "test.status"), "fail");
    }
    for event in &events[1..] {
        assert_eq!(meta(event, "error.type"), "exit");
    }
    assert_eq!(meta(events[2], "test.has_failed_all_retries"), "true");
    assert_eq!(meta(events[2], "test.final_status"), "fail");
}

#[test]
fn a_retry_that_ends_the_process_fails_only_its_test() {
    let cases: &[(&str, &str, &str)] = if cfg!(unix) {
        &[
            ("tests::exits_zero_on_retry", "exit", "exited with code 0"),
            ("tests::exits_one_on_retry", "exit", "exited with code 1"),
            ("tests::aborts_on_retry", "signal", "terminated by signal 6"),
        ]
    } else {
        &[
            ("tests::exits_zero_on_retry", "exit", "exited with code 0"),
            ("tests::exits_one_on_retry", "exit", "exited with code 1"),
        ]
    };
    for (test, kind, message) in cases {
        let name = test.trim_start_matches("tests::");
        let log = fresh_path(&format!("ends-the-process-{name}"));
        let run = run_ignored(
            test,
            &["tests::process_probe"],
            &[
                ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
                ("BASIC_FAIL_FIRST", "1"),
                ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
                ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
            ],
        );
        let stderr = String::from_utf8_lossy(&run.output.stderr);
        assert!(!run.output.status.success(), "{test}: {stderr}");
        let stdout = String::from_utf8_lossy(&run.output.stdout);
        assert!(
            stdout.contains(message),
            "{test}: the run explains why the retry failed: {stdout}"
        );
        assert_eq!(logged(&log, test).len(), 2, "{test}");
        assert_eq!(
            logged(&log, "tests::process_probe").len(),
            1,
            "{test}: the passing test runs once"
        );

        let recorded = run.recorded.lock().unwrap();
        let passed = tests_named(&recorded.events, "basic::tests", "process_probe");
        assert_eq!(passed.len(), 1, "{test}: the passing test is reported once");
        assert_eq!(meta(passed[0], "test.status"), "pass", "{test}");
        assert_eq!(meta(passed[0], "test.final_status"), "pass", "{test}");

        let events = tests_named(&recorded.events, "basic::tests", name);
        assert_eq!(events.len(), 2, "{test}");
        assert_eq!(meta(events[0], "test.status"), "fail", "{test}");
        assert_eq!(meta(events[0], "test.is_retry"), "", "{test}");
        assert_eq!(meta(events[1], "test.status"), "fail", "{test}");
        assert_eq!(meta(events[1], "test.is_retry"), "true", "{test}");
        assert_eq!(meta(events[1], "error.type"), *kind, "{test}");
        assert!(
            meta(events[1], "error.message").contains(message),
            "{test}: {}",
            meta(events[1], "error.message")
        );
        assert_eq!(meta(events[1], "test.has_failed_all_retries"), "true", "{test}");
        assert_eq!(meta(events[1], "test.final_status"), "fail", "{test}");
        let sessions = events_of(&recorded.events, "test_session_end");
        assert_eq!(sessions.len(), 1, "{test}: the test process reports one session");
        assert_eq!(meta(sessions[0], "test.status"), "fail", "{test}");
        assert_eq!(
            meta(sessions[0], "error.message"),
            "",
            "{test}: the test process finishes the session"
        );
    }
}

#[test]
fn retry_output_follows_the_captured_and_nocapture_modes() {
    let captured_log = fresh_path("output-captured");
    let captured = run_ignored(
        "tests::prints_on_every_execution",
        &["tests::process_probe"],
        &[
            ("BASIC_ATTEMPT_LOG", captured_log.to_str().unwrap()),
            ("BASIC_FAIL_FIRST", "1"),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&captured.output.stderr);
    let stdout = String::from_utf8_lossy(&captured.output.stdout);
    assert!(captured.output.status.success(), "{stderr}");
    assert!(!stdout.contains("output-marker"), "the output stays captured: {stdout}");

    let shown_log = fresh_path("output-shown");
    let shown = run_ignored(
        "tests::prints_on_every_execution",
        &["--show-output", "tests::process_probe"],
        &[
            ("BASIC_ATTEMPT_LOG", shown_log.to_str().unwrap()),
            ("BASIC_FAIL_FIRST", "1"),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&shown.output.stderr);
    let stdout = String::from_utf8_lossy(&shown.output.stdout).to_string();
    assert!(shown.output.status.success(), "{stderr}");
    let section = stdout
        .split("---- tests::prints_on_every_execution stdout ----")
        .nth(1)
        .unwrap_or_default();
    assert!(section.contains("output-marker-1"), "{stdout}");
    assert!(
        section.contains("output-marker-2"),
        "the retry output is shown with the output of the test: {stdout}"
    );

    let failing_log = fresh_path("output-failing");
    let failing = run_ignored(
        "tests::prints_on_every_execution",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", failing_log.to_str().unwrap()),
            ("BASIC_FAIL_FIRST", "2"),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&failing.output.stderr);
    let stdout = String::from_utf8_lossy(&failing.output.stdout).to_string();
    assert!(!failing.output.status.success(), "both executions fail: {stderr}");
    assert!(stdout.contains("output-marker-1"), "{stdout}");
    assert!(
        stdout.contains("output-marker-2"),
        "the output of a failed retry is shown: {stdout}"
    );

    let streamed_log = fresh_path("output-streamed");
    let streamed = run_ignored(
        "tests::prints_on_every_execution",
        &["--nocapture"],
        &[
            ("BASIC_ATTEMPT_LOG", streamed_log.to_str().unwrap()),
            ("BASIC_FAIL_FIRST", "1"),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&streamed.output.stderr);
    let stdout = String::from_utf8_lossy(&streamed.output.stdout).to_string();
    assert!(streamed.output.status.success(), "{stderr}");
    assert!(stdout.contains("output-marker-1"), "{stdout}");
    assert!(
        stdout.contains("output-marker-2"),
        "--nocapture streams the output of the retry: {stdout}"
    );
}

#[test]
fn a_retry_replays_what_it_printed_without_a_newline() {
    let log = fresh_path("unflushed-output");
    let run = run_ignored(
        "tests::prints_without_a_newline_on_retry",
        &["--show-output"],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(run.output.status.success(), "{stderr}");
    assert_eq!(logged(&log, "tests::prints_without_a_newline_on_retry").len(), 2);

    let stdout = String::from_utf8_lossy(&run.output.stdout).to_string();
    let section = stdout
        .split("---- tests::prints_without_a_newline_on_retry stdout ----")
        .nth(1)
        .unwrap_or_default();
    assert!(
        section.contains("unflushed-marker-2"),
        "the output the retry did not flush is replayed with the output of the test: {stdout:?}"
    );
}

/// The retry must end while a thread of its own keeps a stream lock it took.
#[cfg(unix)]
#[test]
fn a_retry_that_holds_a_stream_lock_does_not_hold_up_the_run() {
    build_fixture();
    for test in [
        "tests::holds_the_stderr_lock_on_retry",
        "tests::holds_the_stdout_lock_on_retry",
    ] {
        let name = test.trim_start_matches("tests::");
        let log = fresh_path(name);
        let run = run_fixture_within(
            Recorded::default(),
            &["test", "--quiet", "--lib", "--", "--ignored", "--exact", test],
            &[
                ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
                ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
                ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
            ],
            Duration::from_secs(15),
        );
        let stderr = String::from_utf8_lossy(&run.output.stderr);
        assert!(run.output.status.success(), "{test}: {stderr}");

        let executions = logged(&log, test);
        assert_eq!(executions.len(), 2, "{test}: the failed execution and its retry");
        assert_ne!(
            field(&executions[1], "pid"),
            field(&executions[0], "pid"),
            "{test}: the retry runs in a new process"
        );

        let recorded = run.recorded.lock().unwrap();
        let events = tests_named(&recorded.events, "basic::tests", name);
        assert_eq!(events.len(), 2, "{test}");
        assert_eq!(meta(events[1], "test.status"), "pass", "{test}");
        assert_eq!(meta(events[1], "test.retry_reason"), "auto_test_retry", "{test}");
    }
}

/// The retry must end while a thread of its own keeps the stderr lock it took, even when it has
/// no result to report.
#[cfg(unix)]
#[test]
fn a_retry_that_cannot_report_does_not_hold_up_the_run() {
    let binary = build_fixture();
    let test = "tests::holds_the_stderr_lock_on_retry";
    let log = fresh_path("retry-cannot-report");
    std::fs::write(&*log, format!("{test} attempt=1 pid=0 thread=main\n")).unwrap();
    let output = run_retry_worker_within(
        &binary,
        test,
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("DD_TEST_INTERNAL_RETRY_TEST", test),
            ("DD_TEST_INTERNAL_RETRY_OCCURRENCE", "0"),
            ("DD_TEST_INTERNAL_RETRY_RESULT", "/dev/null/not-a-report"),
        ],
        Duration::from_secs(15),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        logged(&log, test).len(),
        2,
        "the retry ran the body that holds the lock: {stderr}"
    );
    assert!(
        !output.status.success(),
        "the retry reports that it could not write its result: {:?} {stderr}",
        output.status
    );
}

#[test]
fn retries_keep_the_arguments_of_the_run() {
    let log = fresh_path("retry-arguments");
    let run = run_ignored(
        "tests::keeps_the_arguments",
        &[],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(run.output.status.success(), "{stderr}");

    let executions = logged(&log, "tests::keeps_the_arguments");
    assert_eq!(executions.len(), 2);
    assert_eq!(
        field(&executions[1], "args"),
        field(&executions[0], "args"),
        "a retry sees the arguments of the run"
    );
    assert!(
        field(&executions[0], "args").contains("tests::keeps_the_arguments"),
        "{}",
        field(&executions[0], "args")
    );
}

#[cfg(unix)]
#[test]
fn a_detached_grandchild_does_not_hold_up_the_run() {
    build_fixture();
    let log = fresh_path("grandchild");
    let ready = fresh_path("grandchild-ready");
    let stop = stop_file("grandchild-stop");
    let run = run_fixture_within(
        Recorded::default(),
        &[
            "test",
            "--quiet",
            "--lib",
            "--",
            "--ignored",
            "--exact",
            "tests::leaves_a_grandchild_running",
        ],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("BASIC_GRANDCHILD_STOP", stop.path().to_str().unwrap()),
            ("BASIC_GRANDCHILD_READY", ready.to_str().unwrap()),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
        Duration::from_secs(15),
    );
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    assert!(run.output.status.success(), "{stderr}");

    assert!(
        ready.exists(),
        "the retry starts the grandchild before it returns, and the grandchild removes the file \
         it marks itself alive with when it ends, so it outlives the run: {stderr}"
    );
    let executions = logged(&log, "tests::leaves_a_grandchild_running");
    assert_eq!(executions.len(), 2);
    assert_eq!(field(&executions[0], "grandchild"), "none");
    assert_ne!(
        field(&executions[1], "grandchild"),
        "none",
        "the retry leaves a process running"
    );

    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(&recorded.events, "basic::tests", "leaves_a_grandchild_running");
    assert_eq!(events.len(), 2);
    assert_eq!(meta(events[1], "test.status"), "pass");
    let sessions = events_of(&recorded.events, "test_session_end");
    assert_eq!(sessions.len(), 1);
    assert_eq!(meta(sessions[0], "test.status"), "pass");
    drop(recorded);

    std::fs::write(stop.path(), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while ready.exists() {
        assert!(
            Instant::now() < deadline,
            "the grandchild ends when the file it polls appears"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!stop.path().exists(), "the grandchild removes its stop file");
}

/// cargo-nextest is required in CI and optional on a developer machine.
fn has_nextest(test: &str) -> bool {
    let version = cargo().args(["nextest", "--version"]).output();
    if version.as_ref().is_ok_and(|output| output.status.success()) {
        return true;
    }
    let reason = match &version {
        Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_string(),
        Err(error) => error.to_string(),
    };
    assert!(
        std::env::var_os("CI").is_none(),
        "cargo-nextest must be installed in CI: {reason}"
    );
    eprintln!("skipping {test}: cargo-nextest is not installed: {reason}");
    false
}

#[test]
fn nextest_reports_one_session_for_the_run() {
    if !has_nextest("nextest_reports_one_session_for_the_run") {
        return;
    }
    let run = run_fixture(
        &["nextest", "run", "--no-fail-fast", "--retries", "2"],
        &[
            ("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", "false"),
            ("DD_TEST_MANAGEMENT_ENABLED", "false"),
        ],
    );
    let nextest_output = String::from_utf8_lossy(&run.output.stderr).to_string();
    assert!(!nextest_output.contains("LEAK"), "{nextest_output}");
    assert!(
        !run.output.status.success(),
        "the failing test fails the run:\n{nextest_output}"
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    while events_of(&run.recorded.lock().unwrap().events, "test_session_end").is_empty() {
        assert!(
            Instant::now() < deadline,
            "nextest exits before the finalizer reports the session:\n{nextest_output}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    {
        let recorded = run.recorded.lock().unwrap();
        let events = &recorded.events;

        assert_eq!(events_of(events, "test_session_end").len(), 1, "one session per run");
        assert_eq!(events_of(events, "test_module_end").len(), 1, "one module per package");
        let session = events_of(events, "test_session_end")[0];
        let module = events_of(events, "test_module_end")[0];
        let (session_id, module_id) = (
            &session["content"]["test_session_id"],
            &module["content"]["test_module_id"],
        );

        let tests = events_of(events, "test");
        assert!(!tests.is_empty());
        let mut suites: Vec<&str> = tests.iter().map(|test| meta(test, "test.suite")).collect();
        suites.sort_unstable();
        suites.dedup();
        let ends: Vec<&Value> = events_of(events, "test_suite_end");
        let mut ended: Vec<&str> = ends.iter().map(|end| meta(end, "test.suite")).collect();
        ended.sort_unstable();
        assert_eq!(ended, suites, "one suite end per suite");

        for event in tests.iter().chain(ends.iter()).chain([&session, &module]) {
            assert_eq!(&event["content"]["test_session_id"], session_id);
            assert_eq!(
                meta(event, "test.working_directory"),
                "fixtures/basic",
                "the session fingerprint is the same on every event of the run"
            );
        }
        for test in &tests {
            assert_eq!(&test["content"]["test_module_id"], module_id);
        }
        let start = |event: &Value| event["content"]["start"].as_i64().expect("every event has a start");
        let (module_start, session_start) = (start(module), start(session));
        assert!(session_start <= module_start, "the session starts before its module");
        for event in tests.iter().chain(ends.iter()) {
            assert!(
                session_start <= start(event),
                "the session starts before every suite and test"
            );
            assert!(
                module_start <= start(event),
                "the module starts before every suite and test"
            );
        }
        for end in &ends {
            let suite = meta(end, "test.suite");
            for test in tests.iter().filter(|test| meta(test, "test.suite") == suite) {
                assert_eq!(test["content"]["test_suite_id"], end["content"]["test_suite_id"]);
            }
        }

        for end in &ends {
            match meta(end, "test.suite") {
                "basic::tests" => assert_eq!(meta(end, "test.status"), "pass", "the last attempt wins"),
                "integration" => assert_eq!(meta(end, "test.status"), "fail"),
                _ => {}
            }
        }
        assert_eq!(meta(module, "test.status"), "fail");
        assert_eq!(meta(session, "test.status"), "fail");
        assert_eq!(meta(session, "test.module"), "basic-fixture");
        assert!(
            meta(session, "test.command").starts_with("cargo-nextest nextest run"),
            "{}",
            meta(session, "test.command")
        );
        let flaky = tests_named(events, "basic::tests", "flaky_once");
        assert_eq!(
            flaky.len(),
            2,
            "one event per attempt, in the order the intake received them"
        );
        assert_eq!(meta(flaky[0], "test.status"), "fail");
        assert_eq!(meta(flaky[0], "test.is_retry"), "", "the first attempt is not a retry");
        assert_eq!(meta(flaky[0], "test.final_status"), "", "nextest retries the failure");
        assert_eq!(meta(flaky[1], "test.status"), "pass");
        assert_eq!(meta(flaky[1], "test.is_retry"), "true");
        assert_eq!(meta(flaky[1], "test.retry_reason"), "external");
        assert_eq!(
            meta(flaky[1], "test.final_status"),
            "pass",
            "the attempt passes before the last of the three nextest allows"
        );
    }

    let nextest_dir = run.read_cache.join("nextest");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let kept = std::fs::read_dir(&nextest_dir)
            .map(|entries| entries.flatten().any(|entry| entry.path().is_dir()))
            .unwrap_or(false);
        if !kept {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{} keeps the directory of the run",
            nextest_dir.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let recorded = run.recorded.lock().unwrap();
    let events = &recorded.events;
    assert_eq!(
        events_of(events, "test_session_end").len(),
        1,
        "the finished finalizer sends no second session"
    );
    assert_eq!(events_of(events, "test_module_end").len(), 1);
    let mut suites: Vec<&str> = events_of(events, "test")
        .iter()
        .map(|test| meta(test, "test.suite"))
        .collect();
    suites.sort_unstable();
    suites.dedup();
    let mut ended: Vec<&str> = events_of(events, "test_suite_end")
        .iter()
        .map(|end| meta(end, "test.suite"))
        .collect();
    ended.sort_unstable();
    assert_eq!(ended, suites, "one suite end per suite, with no duplicate");
}

#[test]
fn nextest_finalizes_the_last_attempt_of_a_test_that_keeps_failing() {
    if !has_nextest("nextest_finalizes_the_last_attempt_of_a_test_that_keeps_failing") {
        return;
    }
    let run = run_fixture(
        &[
            "nextest",
            "run",
            "--no-fail-fast",
            "--retries",
            "1",
            "--lib",
            "flaky_once",
        ],
        &[
            ("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", "false"),
            ("DD_TEST_MANAGEMENT_ENABLED", "false"),
            ("BASIC_FLAKY_FAILURES", "10"),
        ],
    );
    let nextest_output = String::from_utf8_lossy(&run.output.stderr).to_string();
    assert!(
        !run.output.status.success(),
        "flaky_once fails every attempt:\n{nextest_output}"
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    while events_of(&run.recorded.lock().unwrap().events, "test_session_end").is_empty() {
        assert!(
            Instant::now() < deadline,
            "nextest exits before the finalizer reports the session:\n{nextest_output}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let recorded = run.recorded.lock().unwrap();
    let flaky = tests_named(&recorded.events, "basic::tests", "flaky_once");
    assert_eq!(
        flaky.len(),
        2,
        "one event per attempt, in the order the intake received them"
    );
    assert_eq!(meta(flaky[0], "test.status"), "fail");
    assert_eq!(meta(flaky[0], "test.is_retry"), "");
    assert_eq!(meta(flaky[0], "test.final_status"), "", "nextest retries the failure");
    assert_eq!(meta(flaky[1], "test.status"), "fail");
    assert_eq!(meta(flaky[1], "test.is_retry"), "true");
    assert_eq!(meta(flaky[1], "test.retry_reason"), "external");
    assert_eq!(meta(flaky[1], "test.final_status"), "fail");
    assert_eq!(
        meta(flaky[1], "test.has_failed_all_retries"),
        "",
        "Auto Test Retries are off, so an attempt runs the test once"
    );
}

#[test]
fn nextest_reports_tests_beside_the_scheduled_one_as_first_executions() {
    if !has_nextest("nextest_reports_tests_beside_the_scheduled_one_as_first_executions") {
        return;
    }
    let run = run_fixture(
        &[
            "nextest",
            "run",
            "--retries",
            "1",
            "--lib",
            "flaky_once",
            "--config-file",
            "nextest-extra-args.toml",
        ],
        &[
            ("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", "false"),
            ("DD_TEST_MANAGEMENT_ENABLED", "false"),
        ],
    );
    let nextest_output = String::from_utf8_lossy(&run.output.stderr).to_string();
    assert!(
        run.output.status.success(),
        "flaky_once passes on its second attempt:\n{nextest_output}"
    );

    let recorded = run.recorded.lock().unwrap();
    let flaky = tests_named(&recorded.events, "basic::tests", "flaky_once");
    assert_eq!(flaky.len(), 2, "one event per attempt");
    assert_eq!(meta(flaky[1], "test.retry_reason"), "external");

    let extra = tests_named(&recorded.events, "basic::tests", "passes");
    assert_eq!(extra.len(), 2, "libtest runs it in both attempts");
    for event in extra {
        assert_eq!(meta(event, "test.is_retry"), "", "nextest did not schedule it");
        assert_eq!(meta(event, "test.retry_reason"), "");
        assert_eq!(meta(event, "test.final_status"), "pass");
    }
}

#[test]
fn nextest_retries_run_in_a_new_process() {
    if !has_nextest("nextest_retries_run_in_a_new_process") {
        return;
    }
    let log = fresh_path("nextest-retries");
    let run = run_fixture(
        &[
            "nextest",
            "run",
            "--no-fail-fast",
            "--retries",
            "0",
            "--run-ignored",
            "only",
            "--lib",
            "process_global_state",
        ],
        &[
            ("BASIC_ATTEMPT_LOG", log.to_str().unwrap()),
            ("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "1"),
        ],
    );
    let nextest_output = String::from_utf8_lossy(&run.output.stderr).to_string();
    assert!(!nextest_output.contains("LEAK"), "{nextest_output}");
    assert!(
        run.output.status.success(),
        "the retry passes the test, so nextest passes the run:\n{nextest_output}"
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    while events_of(&run.recorded.lock().unwrap().events, "test_session_end").is_empty() {
        assert!(
            Instant::now() < deadline,
            "nextest exits before the finalizer reports the session:\n{nextest_output}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let executions = logged(&log, "tests::process_global_state");
    assert_eq!(executions.len(), 2, "the attempt nextest runs and the retry");
    assert_ne!(
        field(&executions[1], "pid"),
        field(&executions[0], "pid"),
        "the retry runs in a new process"
    );
    assert_eq!(field(&executions[1], "once"), field(&executions[1], "pid"));

    let recorded = run.recorded.lock().unwrap();
    let events = tests_named(&recorded.events, "basic::tests", "process_global_state");
    assert_eq!(events.len(), 2);
    assert_eq!(meta(events[0], "test.status"), "fail");
    assert_eq!(meta(events[0], "test.failure_suppression_reason"), "auto_test_retry");
    assert_eq!(meta(events[1], "test.status"), "pass");
    assert_eq!(meta(events[1], "test.retry_reason"), "auto_test_retry");
    assert_eq!(meta(events[1], "test.final_status"), "pass");
    assert_eq!(events_of(&recorded.events, "test_session_end").len(), 1);
}

#[test]
fn reports_and_controls_the_fixture() {
    let counter = fresh_path("reports-and-controls-counter");
    let run = run_fixture(
        &["test", "--no-fail-fast", "--quiet"],
        &[("BASIC_FLAKY_COUNTER", counter.to_str().unwrap())],
    );
    let output = &run.output;
    assert!(
        output.status.success(),
        "the quarantined failure and the retried flaky test must not fail the run:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let recorded = run.recorded.lock().unwrap();
    let events = &recorded.events;
    let count = |kind: &str| {
        events
            .iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some(kind))
            .count()
    };
    assert_eq!(count("test_session_end"), 3, "one session per test binary");
    assert_eq!(count("test_module_end"), 3);
    let requests = |path: &str| recorded.paths.iter().filter(|p| p.as_str() == path).count();
    assert_eq!(
        [
            requests("/api/v2/libraries/tests/services/setting"),
            requests("/api/v2/ci/libraries/tests"),
            requests("/api/v2/test/libraries/test-management/tests"),
        ],
        [1, 1, 1],
        "the three test binaries share the backend responses"
    );
    let responses: Vec<Value> = std::fs::read_dir(&run.read_cache)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|entry| serde_json::from_slice::<Value>(&entry).ok())
        .map(|entry| entry["response"].clone())
        .collect();
    let details = responses.iter().filter(|r| **r != Value::Bool(true)).count();
    assert_eq!(details, 4, "three backend responses and the local git tags: {details}");
    let markers = responses.len() - details;
    assert!(markers <= 1, "at most one native git key marker, not {markers}");

    assert!(!recorded.session_names.is_empty());
    assert!(recorded
        .session_names
        .iter()
        .all(|name| name == "cargo test --no-fail-fast --quiet"));
    assert!(events_of(events, "test")
        .iter()
        .all(|t| meta(t, "test.command") == "cargo test --no-fail-fast --quiet"));

    let flaky = tests_named(events, "basic::tests", "flaky_once");
    assert_eq!(flaky.len(), 2, "ATR retries the failed execution once");
    assert_eq!(meta(flaky[0], "test.failure_suppression_reason"), "auto_test_retry");
    assert_eq!(meta(flaky[1], "test.retry_reason"), "auto_test_retry");

    let new = tests_named(events, "basic::tests::nested", "deep");
    assert_eq!(new.len(), 3, "EFD runs the new test 3 times");
    assert!(new.iter().all(|e| meta(e, "test.is_new") == "true"));

    let disabled = tests_named(events, "basic::tests", "passes");
    assert_eq!(disabled.len(), 1);
    assert_eq!(meta(disabled[0], "test.status"), "skip");
    assert_eq!(meta(disabled[0], "test.final_status"), "skip");
    assert_eq!(
        meta(disabled[0], "test.skip_reason"),
        "Flaky test is disabled by Datadog"
    );

    let quarantined = tests_named(events, "integration", "fails");
    assert!(quarantined.iter().all(|e| meta(e, "test.status") == "fail"));
    assert!(quarantined
        .iter()
        .all(|e| meta(e, "test.failure_suppression_reason") == "quarantine"));
    let final_statuses: Vec<_> = quarantined
        .iter()
        .filter_map(|e| e["content"]["meta"]["test.final_status"].as_str())
        .collect();
    assert_eq!(
        final_statuses,
        ["pass"],
        "libtest sees the suppressed failure as a pass"
    );
    assert_eq!(
        meta(quarantined[0], "error.message"),
        "assertion `left == right` failed: math is broken\n  left: 2\n right: 3"
    );

    let ignored = tests_named(events, "basic::tests", "ignored");
    assert_eq!(meta(ignored[0], "test.skip_reason"), "not ready");
    assert_eq!(meta(ignored[0], "test.source.file"), "fixtures/basic/src/lib.rs");

    let sessions: Vec<_> = events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("test_session_end"))
        .collect();
    assert!(sessions.iter().all(|s| meta(s, "test.status") == "pass"));
    assert!(sessions
        .iter()
        .all(|s| meta(s, "test.test_management.enabled") == "true"));
}

/// The package the code owner tests write into a repository of their own, so that
/// the `CODEOWNERS` they declare is the one the run finds. Its tests live in four
/// files, which the rules below match differently.
const OWNERS_MANIFEST: &str = r#"[package]
name = "owners-fixture"
version = "0.0.0"
edition = "2021"

[lib]
name = "owners_fixture"
"#;

const OWNERS_LIB: &str = r#"#[cfg(test)]
mod module;

pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_test_of_the_library() {
        assert_eq!(super::add(1, 2), 3);
    }
}
"#;

const OWNERS_MODULE: &str = r#"#[test]
fn a_test_of_a_module() {
    assert_eq!(2 + 2, 4);
}
"#;

const OWNERS_INTEGRATION: &str = r#"#[test]
fn a_test_of_the_integration_tests() {
    assert_eq!(2 + 3, 5);
}
"#;

const OWNERS_OTHER: &str = r#"#[test]
fn a_test_that_no_rule_matches() {
    assert_eq!(4 + 4, 8);
}
"#;

/// The suite of each file of the package.
const OWNED_SUITE: &str = "integration";
const UNOWNED_SUITE: &str = "other";
const CLEARED_SUITE: &str = "owners_fixture::tests";
const SECTION_SUITE: &str = "owners_fixture::module";

/// The rules the two dialects are read with: the last rule of a section that
/// matches wins, a rule without owners clears the match, and a section adds its
/// own owners unless an exclusion takes the path out of it.
const OWNERS_CODEOWNERS: &str = r#"# The last matching rule wins.
tests/integration.rs @not-this-one
/tests/integration.rs @integration @second

# A rule without owners clears what the rules before it matched.
src/lib.rs @library
src/lib.rs

[Backend]
src/module.rs @backend

[Frontend]
src/module.rs @frontend
!src/module.rs
"#;

/// The variables that point git at another repository, removed so that the fixture
/// repository is the one git reads and writes.
const GIT_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
];

fn git(dir: &Path, args: &[&str]) {
    let mut command = Command::new("git");
    command.args([
        "-c",
        "user.name=d",
        "-c",
        "user.email=d@example.com",
        "-c",
        "commit.gpgsign=false",
    ]);
    for var in GIT_VARS {
        command.env_remove(var);
    }
    let output = command.args(args).current_dir(dir).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A package of its own, in a git repository of its own, removed when it goes away.
struct TempRepo {
    dir: PathBuf,
}

impl TempRepo {
    fn new(name: &str) -> TempRepo {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dd-test-e2e-{name}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut repo = TempRepo { dir };
        for (path, content) in [
            ("Cargo.toml", OWNERS_MANIFEST),
            ("src/lib.rs", OWNERS_LIB),
            ("src/module.rs", OWNERS_MODULE),
            ("tests/integration.rs", OWNERS_INTEGRATION),
            ("tests/other.rs", OWNERS_OTHER),
        ] {
            let path = repo.dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
        }
        git(&repo.dir, &["init", "-q"]);
        git(&repo.dir, &["add", "-A"]);
        git(&repo.dir, &["commit", "-qm", "fixture"]);
        // The wrapper resolves the repository root through git, which reports the
        // path without the symbolic links of the temporary directory.
        repo.dir = repo.dir.canonicalize().unwrap();
        repo
    }

    fn write_codeowners(&self, content: &str) {
        let path = self.dir.join(".github/CODEOWNERS");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Run {
        // The package is rebuilt by every run, so a target directory of its own keeps
        // a concurrent run from replacing the binaries this one is executing.
        let target_dir = self.dir.join("target");
        let target_dir = target_dir.to_str().unwrap();
        let (mut command, read_cache, recorded) = command_in(
            &self.dir,
            Recorded::default(),
            args,
            &[("CARGO_TARGET_DIR", target_dir)],
        );
        let output = command.output().unwrap();
        Run {
            output,
            recorded,
            read_cache,
        }
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Waits for the agents to report what `ready` describes, which they send after
/// the test binaries exit.
fn wait_until(run: &Run, what: &str, ready: impl Fn(&Recorded) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready(&run.recorded.lock().unwrap()) {
        assert!(Instant::now() < deadline, "the run reports {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_suites(run: &Run) {
    wait_until(run, "every suite", |recorded| {
        [CLEARED_SUITE, SECTION_SUITE, OWNED_SUITE, UNOWNED_SUITE]
            .iter()
            .all(|suite| {
                events_of(&recorded.events, "test_suite_end")
                    .iter()
                    .any(|event| meta(event, "test.suite") == *suite)
            })
    });
}

/// The tags of each telemetry point the intake received for a metric.
fn metric_tags(recorded: &Recorded, metric: &str) -> Vec<Vec<String>> {
    let mut tags = Vec::new();
    for request in &recorded.telemetry {
        let messages: &[Value] = match request["request_type"].as_str() {
            Some("message-batch") => request["payload"].as_array().map(Vec::as_slice).unwrap_or_default(),
            Some("generate-metrics") => std::slice::from_ref(request),
            _ => continue,
        };
        for message in messages
            .iter()
            .filter(|message| message["request_type"] == "generate-metrics")
        {
            let series = message
                .pointer("/payload/series")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            for serie in series.iter().filter(|serie| serie["metric"] == metric) {
                tags.push(
                    serie["tags"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                );
            }
        }
    }
    tags
}

fn has_tag(tags: &[String], tag: &str) -> bool {
    tags.iter().any(|candidate| candidate == tag)
}

/// The telemetry points that name a code owner, which only the session may.
fn points_with_codeowners(points: &[Vec<String>]) -> Vec<&Vec<String>> {
    points
        .iter()
        .filter(|tags| tags.iter().any(|tag| tag.starts_with("has_codeowner")))
        .collect()
}

/// Waits for the telemetry of every test binary of the run, three for this package.
fn wait_for_telemetry(run: &Run) {
    wait_until(run, "the metrics of every test binary", |recorded| {
        ["event_created", "event_finished"].into_iter().all(|metric| {
            metric_tags(recorded, metric)
                .iter()
                .filter(|tags| has_tag(tags, "event_type:session"))
                .count()
                >= 3
        })
    });
}

/// Checks the code owner tag of both the tests and the end of a suite.
fn assert_codeowners(events: &[Value], suite: &str, expected: Option<&str>) {
    let of_suite: Vec<&Value> = events
        .iter()
        .filter(|event| matches!(event["type"].as_str(), Some("test" | "test_suite_end")))
        .filter(|event| meta(event, "test.suite") == suite)
        .collect();
    assert!(
        of_suite.iter().any(|event| event["type"] == "test")
            && of_suite.iter().any(|event| event["type"] == "test_suite_end"),
        "the run reports the tests and the end of {suite}"
    );
    for event in of_suite {
        let reported = event
            .pointer("/content/meta")
            .and_then(Value::as_object)
            .and_then(|meta| meta.get("test.codeowners"));
        assert_eq!(
            reported.and_then(Value::as_str),
            expected,
            "the {} event of {suite}",
            event["type"]
        );
    }
}

#[test]
fn reports_the_code_owners_of_the_files_the_tests_live_in() {
    let repo = TempRepo::new("codeowners");
    repo.write_codeowners(OWNERS_CODEOWNERS);
    let run = repo.run(&["test", "--quiet"]);
    assert!(
        run.output.status.success(),
        "{}",
        String::from_utf8_lossy(&run.output.stderr)
    );
    wait_for_suites(&run);
    wait_for_telemetry(&run);

    let recorded = run.recorded.lock().unwrap();
    let events = &recorded.events;
    assert_codeowners(events, OWNED_SUITE, Some(r#"["@integration","@second"]"#));
    assert_codeowners(events, SECTION_SUITE, Some(r#"["@backend"]"#));
    assert_codeowners(events, CLEARED_SUITE, None);
    assert_codeowners(events, UNOWNED_SUITE, None);

    for metric in ["event_created", "event_finished"] {
        let points = metric_tags(&recorded, metric);
        let sessions: Vec<&Vec<String>> = points
            .iter()
            .filter(|tags| has_tag(tags, "event_type:session"))
            .collect();
        assert!(!sessions.is_empty(), "the run reports the {metric} of its session");
        assert!(
            sessions.iter().all(|tags| has_tag(tags, "has_codeowner:true")),
            "every session of the run declares its code owners: {sessions:?}"
        );
        let tagged = points_with_codeowners(&points);
        assert!(!tagged.is_empty(), "the run reports the {metric} of a code owner");
        assert!(
            tagged.iter().all(|tags| has_tag(tags, "event_type:session")),
            "only the session declares its code owners: {tagged:?}"
        );
    }
}

#[test]
fn reports_no_code_owners_without_a_codeowners_file() {
    let repo = TempRepo::new("no-codeowners");
    let run = repo.run(&["test", "--quiet"]);
    assert!(
        run.output.status.success(),
        "{}",
        String::from_utf8_lossy(&run.output.stderr)
    );
    wait_for_suites(&run);
    wait_for_telemetry(&run);

    let recorded = run.recorded.lock().unwrap();
    let events = &recorded.events;
    for suite in [OWNED_SUITE, SECTION_SUITE, CLEARED_SUITE, UNOWNED_SUITE] {
        assert_codeowners(events, suite, None);
    }
    for metric in ["event_created", "event_finished"] {
        let points = metric_tags(&recorded, metric);
        assert!(
            !points.is_empty(),
            "the run reports the {metric} of its tests and session"
        );
        let tagged = points_with_codeowners(&points);
        assert!(tagged.is_empty(), "no metric declares code owners: {tagged:?}");
        assert!(
            points.iter().any(|tags| has_tag(tags, "event_type:session")),
            "the run reports the metric of its session"
        );
    }
}

/// A directory only this run uses, removed when it goes away.
struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(name: &str) -> TempDir {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "dd-test-e2e-{name}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

/// Runs a test binary the way a build system does, without the environment of the
/// developer who runs the tests.
fn run_test_binary(binary: &Path, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    Command::new(binary)
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn payloads(outputs: &Path) -> Vec<Value> {
    let dir = outputs.join("payloads").join("tests");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("reading {}: {error}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "the run writes a payload to {}", dir.display());
    paths
        .iter()
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            assert!(name.starts_with("span_events_") && name.ends_with(".json"), "{name}");
            let text = String::from_utf8(std::fs::read(path).unwrap())
                .unwrap_or_else(|error| panic!("{name} is UTF-8: {error}"));
            serde_json::from_str(&text).unwrap_or_else(|error| panic!("{name} is JSON: {error}"))
        })
        .collect()
}

fn written_events(payloads: &[Value]) -> Vec<Value> {
    payloads
        .iter()
        .flat_map(|payload| payload["events"].as_array().cloned().unwrap_or_default())
        .collect()
}

fn assert_payload(payload: &Value, session_name: &str) {
    assert_eq!(payload["version"], 1);
    let common = &payload["metadata"]["*"];
    assert_eq!(common["language"], "rust");
    for field in ["runtime-id", "library_version", "env"] {
        assert!(
            !common[field].as_str().unwrap_or_default().is_empty(),
            "{field}: {common}"
        );
    }
    for kind in ["test", "test_suite_end", "test_module_end", "test_session_end"] {
        assert_eq!(payload["metadata"][kind]["test_session.name"], session_name, "{kind}");
    }
}

/// The source of a test binary that links the harness without Cargo or the wrapper.
const TINY_TESTS: &str = r#"#[test]
fn passes() {
    assert_eq!(2 + 2, 4);
}

#[test]
fn fails() {
    assert_eq!(2 + 2, 5, "the sum is wrong");
}
"#;

/// The `rustc` of the toolchain `DD_TEST_E2E_TOOLCHAIN` selects.
fn rustc() -> Command {
    match std::env::var("DD_TEST_E2E_TOOLCHAIN") {
        Ok(toolchain) => {
            let mut command = Command::new("rustup");
            command.args(["run", &toolchain, "rustc"]);
            command
        }
        Err(_) => Command::new("rustc"),
    }
}

fn compile(command: &mut Command, what: &str) {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "compiling {what}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn crate_source(crate_name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("../../crates/{crate_name}/src/lib.rs"))
}

/// The `--cfg` the harness needs for the libtest of the toolchain that compiles it.
fn libtest_cfg(dir: &Path) -> Option<&'static str> {
    let supports = |item: &str| {
        let source = dir.join("probe.rs");
        std::fs::write(
            &source,
            format!("#![feature(test)]\nextern crate test;\npub fn probe() {{ let _ = {item}; }}\n"),
        )
        .unwrap();
        rustc()
            .env("RUSTC_BOOTSTRAP", "dd_test_probe")
            .args([
                "--crate-name",
                "dd_test_probe",
                "--crate-type",
                "lib",
                "--edition",
                "2021",
                "--emit",
                "metadata",
            ])
            .arg("--out-dir")
            .arg(dir.join("probe"))
            .arg(&source)
            .output()
            .is_ok_and(|output| output.status.success())
    };
    if supports("test::test_main_env_args") {
        Some("dd_test_env_args")
    } else if supports("test::test_main_with_exit_callback::<fn()>") {
        Some("dd_test_exit_callback")
    } else {
        None
    }
}

/// Builds the harness with `rustc`, the way the wrapper does, and returns the rlib
/// a test binary links against.
fn build_harness(dir: &Path) -> PathBuf {
    let rlib = |crate_name: &str| dir.join(format!("lib{crate_name}.rlib"));
    compile(
        rustc()
            .args([
                "--crate-name",
                "dd_test_core",
                "--crate-type",
                "rlib",
                "--edition",
                "2021",
            ])
            .arg("--out-dir")
            .arg(dir)
            .arg(crate_source("dd-test-core")),
        "dd-test-core",
    );
    let mut harness = rustc();
    harness
        .env("RUSTC_BOOTSTRAP", "dd_test_harness")
        .args([
            "--crate-name",
            "dd_test_harness",
            "--crate-type",
            "rlib",
            "--edition",
            "2021",
        ])
        .arg("--extern")
        .arg(format!("dd_test_core={}", rlib("dd_test_core").display()))
        .arg("-L")
        .arg(format!("dependency={}", dir.display()))
        .arg("--out-dir")
        .arg(dir);
    if let Some(cfg) = libtest_cfg(dir) {
        harness.args(["--cfg", cfg]);
    }
    compile(harness.arg(crate_source("dd-test-harness")), "dd-test-harness");
    rlib("dd_test_harness")
}

/// A Bazel test binary writes its results to the outputs directory, with the shard
/// and the target it was given, and sends nothing.
#[cfg(unix)]
#[test]
fn a_file_mode_run_writes_the_results_beside_the_outputs() {
    let (url, recorded) = fake_intake(Recorded::default());
    let binary = build_fixture();
    let dir = temp_dir("file-mode");
    let runfiles = dir.join("runfiles");
    let workspace = runfiles.join("example_ws");
    let outputs = dir.join("outputs");
    let working_dir = workspace.join("crates/basic");
    for path in [&outputs, &working_dir] {
        std::fs::create_dir_all(path).unwrap();
    }
    let target_metadata = workspace.join("tools/target.json");
    std::fs::create_dir_all(target_metadata.parent().unwrap()).unwrap();
    let metadata = r#"{"target":"//crates/basic:unit","tags":["unit"]}"#;
    std::fs::write(&target_metadata, metadata).unwrap();

    let output = run_test_binary(
        &binary,
        &working_dir,
        &["--exact", "tests::passes", "tests::flaky_once"],
        &[
            ("RUNFILES_DIR", runfiles.to_str().unwrap()),
            ("TEST_WORKSPACE", "example_ws"),
            ("TEST_UNDECLARED_OUTPUTS_DIR", outputs.to_str().unwrap()),
            ("DD_TEST_OPTIMIZATION_PAYLOADS_IN_FILES", "true"),
            (
                "DD_TEST_OPTIMIZATION_BAZEL_TARGET_METADATA_FILE",
                "_main/tools/target.json",
            ),
            ("DD_CIVISIBILITY_AGENTLESS_URL", url.as_str()),
            ("DD_INSTRUMENTATION_TELEMETRY_URL", url.as_str()),
            ("DD_TEST_CRATE_NAME", "custom_crate"),
            ("DD_TEST_MODULE", "custom-module"),
            ("TEST_TARGET", "//crates/basic:unit"),
            ("TEST_TOTAL_SHARDS", "3"),
            ("TEST_SHARD_INDEX", "1"),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the failing test fails the run: {stderr}");
    let recorded = recorded.lock().unwrap();
    assert_eq!(
        recorded.connections.load(Ordering::Relaxed),
        0,
        "the run sends nothing to the intake: {:?}",
        recorded.paths
    );

    let payloads = payloads(&outputs);
    for payload in &payloads {
        assert_payload(payload, "//crates/basic:unit (shard 2/3)");
    }
    let events = written_events(&payloads);
    let tests = events_of(&events, "test");
    assert_eq!(tests.len(), 2, "the binary runs one passing and one failing test");
    for kind in ["test_suite_end", "test_module_end", "test_session_end"] {
        assert_eq!(events_of(&events, kind).len(), 1, "{kind}");
    }
    for event in &events {
        assert_eq!(meta(event, "test.module"), "custom-module", "{:?}", event["type"]);
        assert_eq!(meta(event, "bazel.shard.index"), "2", "{:?}", event["type"]);
        assert_eq!(meta(event, "bazel.shard.total"), "3", "{:?}", event["type"]);
        assert_eq!(
            meta(event, "test.working_directory"),
            "crates/basic",
            "{:?}",
            event["type"]
        );
        let tags: Vec<&String> = event["content"]["meta"].as_object().unwrap().keys().collect();
        assert!(
            tags.iter()
                .all(|tag| !tag.starts_with("git.") && *tag != "test.codeowners"),
            "the run reports no repository or owner tags: {tags:?}"
        );
    }
    let passed = tests_named(&events, "custom_crate::tests", "passes");
    assert_eq!(passed.len(), 1);
    assert_eq!(meta(passed[0], "test.status"), "pass");
    assert_eq!(passed[0]["content"]["error"], 0);
    let failed = tests_named(&events, "custom_crate::tests", "flaky_once");
    assert_eq!(failed.len(), 1, "the flaky test runs once, without retries");
    assert_eq!(meta(failed[0], "test.status"), "fail");
    assert_eq!(failed[0]["content"]["error"], 1);
    for test in &tests {
        assert_eq!(meta(test, "test.source.file"), "src/lib.rs");
    }

    let staged = outputs.join("bazel_target_metadata.json");
    assert!(
        std::fs::symlink_metadata(&staged).unwrap().is_file(),
        "the run copies the target metadata, not a link to it"
    );
    assert_eq!(std::fs::read_to_string(&staged).unwrap(), metadata);
}

/// A file mode run without an outputs directory reports nothing, and does not fall
/// back to sending the results.
#[cfg(unix)]
#[test]
fn a_file_mode_run_without_an_outputs_directory_sends_nothing() {
    let (url, recorded) = fake_intake(Recorded::default());
    let binary = build_fixture();
    let dir = temp_dir("file-mode-no-outputs");

    let output = run_test_binary(
        &binary,
        &dir,
        &["--exact", "tests::passes"],
        &[
            ("DD_TEST_OPTIMIZATION_PAYLOADS_IN_FILES", "true"),
            ("DD_API_KEY", "test"),
            ("DD_CIVISIBILITY_AGENTLESS_URL", url.as_str()),
            ("DD_INSTRUMENTATION_TELEMETRY_URL", url.as_str()),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "the passing test passes: {stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("1 passed"), "the test runs: {stdout}");
    assert!(
        stderr.contains("TEST_UNDECLARED_OUTPUTS_DIR is not set"),
        "the run explains why it reports nothing: {stderr}"
    );
    let recorded = recorded.lock().unwrap();
    assert_eq!(
        recorded.connections.load(Ordering::Relaxed),
        0,
        "the run does not fall back to the intake: {:?}",
        recorded.paths
    );
}

/// A test binary built by `rustc` alone links the harness, and finds the agent
/// through the runfiles tree.
#[cfg(unix)]
#[test]
fn a_test_binary_links_the_harness_without_the_wrapper() {
    let dir = temp_dir("direct-harness");
    let harness = build_harness(&dir);
    let source = dir.join("tests/tiny_tests.rs");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, TINY_TESTS).unwrap();
    let binary = dir.join("bin/tiny_tests");
    compile(
        rustc()
            .current_dir(&dir)
            .args(["--test", "--edition", "2021", "--crate-name", "tiny_tests"])
            .arg("--extern")
            .arg(format!("test={}", harness.display()))
            .arg("-L")
            .arg(format!("dependency={}", dir.display()))
            .arg("--out-dir")
            .arg(binary.parent().unwrap())
            .arg("tests/tiny_tests.rs"),
        "the test binary",
    );

    let runfiles = dir.join("runfiles");
    let tools = runfiles.join("_main/tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_dd-test-wrapper"), tools.join("dd-test-wrapper")).unwrap();
    let working_dir = runfiles.join("_main/crates/tiny");
    let outputs = dir.join("outputs");
    for path in [&working_dir, &outputs] {
        std::fs::create_dir_all(path).unwrap();
    }

    let output = run_test_binary(
        &binary,
        &working_dir,
        &[],
        &[
            ("PATH", ""),
            ("RUNFILES_DIR", runfiles.to_str().unwrap()),
            ("TEST_WORKSPACE", "_main"),
            ("DD_TEST_AGENT", "_main/tools/dd-test-wrapper"),
            ("TEST_UNDECLARED_OUTPUTS_DIR", outputs.to_str().unwrap()),
            ("DD_TEST_OPTIMIZATION_PAYLOADS_IN_FILES", "true"),
            ("DD_TEST_CRATE_NAME", "tiny_crate"),
            ("DD_TEST_MODULE", "tiny-module"),
            ("TEST_TARGET", "//tiny:test"),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the failing test fails the run: {stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("1 passed; 1 failed"),
        "the binary runs both tests: {stdout}"
    );

    let payloads = payloads(&outputs);
    for payload in &payloads {
        assert_payload(payload, "//tiny:test");
    }
    let events = written_events(&payloads);
    for kind in ["test_suite_end", "test_module_end", "test_session_end"] {
        assert_eq!(events_of(&events, kind).len(), 1, "{kind}");
    }
    let passed = tests_named(&events, "tiny_crate", "passes");
    assert_eq!(passed.len(), 1);
    assert_eq!(meta(passed[0], "test.status"), "pass");
    let failed = tests_named(&events, "tiny_crate", "fails");
    assert_eq!(failed.len(), 1);
    assert_eq!(meta(failed[0], "test.status"), "fail");
    for event in &events {
        assert_eq!(meta(event, "test.module"), "tiny-module", "{:?}", event["type"]);
    }
    for test in events_of(&events, "test") {
        assert_eq!(meta(test, "test.source.file"), "tests/tiny_tests.rs");
    }
}
