// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Builds and runs `fixtures/basic` through the wrapper against a fake intake.
//! `DD_TEST_E2E_TOOLCHAIN` selects the toolchain that builds the fixture, and so the harness.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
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
    paths: Vec<String>,
    settings_requests: Vec<Value>,
    events: Vec<Value>,
    session_names: Vec<String>,
}

fn serve(listener: TcpListener, recorded: Arc<Mutex<Recorded>>) {
    for stream in listener.incoming().flatten() {
        let recorded = Arc::clone(&recorded);
        std::thread::spawn(move || handle(stream, &recorded));
    }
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
        if path == "/api/v2/citestcycle" {
            if gzip {
                let mut decoded = Vec::new();
                flate2::read::GzDecoder::new(body.as_slice())
                    .read_to_end(&mut decoded)
                    .unwrap();
                body = decoded;
            }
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
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(intake));
    let server_state = Arc::clone(&recorded);
    std::thread::spawn(move || serve(listener, server_state));

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read_cache = root.join(format!("target/e2e/read-cache/{}", url.rsplit(':').next().unwrap()));
    let _ = std::fs::remove_dir_all(&read_cache);
    let mut command = cargo();
    for var in CI_PROVIDER_VARS {
        command.env_remove(var);
    }
    let output = command
        .args(args)
        .current_dir(root.join("fixtures/basic"))
        .env("CARGO_TARGET_DIR", root.join("target/e2e"))
        .env("RUSTC_WORKSPACE_WRAPPER", env!("CARGO_BIN_EXE_dd-test-wrapper"))
        .env("DD_CIVISIBILITY_AGENTLESS_URL", &url)
        .env("DD_API_KEY", "test")
        .env("DD_TEST_READ_CACHE_DIR", &read_cache)
        .env("DD_GIT_REPOSITORY_URL", "https://github.com/DataDog/dd-test-rs.git")
        .env("DD_GIT_COMMIT_SHA", "0123456789abcdef0123456789abcdef01234567")
        .env_remove("RUSTC_WRAPPER")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    Run {
        output,
        recorded,
        read_cache,
    }
}

fn events_of<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some(kind))
        .collect()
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
    let env = [("RUSTC_BOOTSTRAP", "1")];

    let ensure = run_fixture(&args("--ensure-time"), &env);
    let stderr = String::from_utf8_lossy(&ensure.output.stderr);
    assert!(!ensure.output.status.success(), "the flaky failure is not retried");
    assert!(
        stderr.contains("--ensure-time is set, so each test runs once, without retries"),
        "{stderr}"
    );
    let recorded = ensure.recorded.lock().unwrap();
    assert_eq!(tests_named(&recorded.events, "basic::tests", "flaky_once").len(), 1);
    assert_eq!(tests_named(&recorded.events, "basic::tests::nested", "deep").len(), 1);

    let report = run_fixture(&args("--report-time"), &env);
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
fn reports_and_controls_the_fixture() {
    let run = run_fixture(&["test", "--no-fail-fast", "--quiet"], &[]);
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
