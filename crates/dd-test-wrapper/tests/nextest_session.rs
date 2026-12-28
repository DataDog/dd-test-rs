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
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);
const FAKE_NEXTEST_ENV: &str = "DD_TEST_NEXTEST_SESSION_FAKE_NEXTEST";

/// CI provider and Datadog/Git override env vars scrubbed from child agents so
/// tests are deterministic locally and under GitHub Actions or other CI.
const SCRUBBED_ENV_VARS: &[&str] = &[
    "APPVEYOR",
    "TF_BUILD",
    "BITBUCKET_COMMIT",
    "BUDDY",
    "BUILDKITE",
    "CIRCLECI",
    "GITHUB_SHA",
    "GITHUB_REPOSITORY",
    "GITHUB_SERVER_URL",
    "GITLAB_CI",
    "JENKINS_URL",
    "TEAMCITY_VERSION",
    "TRAVIS",
    "BITRISE_BUILD_SLUG",
    "CF_BUILD_ID",
    "CODEBUILD_INITIATOR",
    "DRONE",
    "DD_SERVICE",
    "DD_ENV",
    "DD_TAGS",
    "DD_TEST_OPTIMIZATION_RUNTIME_TAGS",
    "DD_TEST_SESSION_NAME",
    "DD_GIT_REPOSITORY_URL",
    "DD_GIT_COMMIT_SHA",
    "DD_GIT_BRANCH",
    "DD_GIT_TAG",
];

struct Rendezvous {
    state: Mutex<(usize, bool)>,
    wake: Condvar,
    total: usize,
}

impl Rendezvous {
    fn new(total: usize) -> Arc<Rendezvous> {
        Arc::new(Rendezvous {
            state: Mutex::new((0, false)),
            wake: Condvar::new(),
            total,
        })
    }

    fn arrive(&self, timeout: Duration) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 += 1;
        if guard.0 == self.total {
            self.wake.notify_all();
            return !guard.1;
        }
        let (guard, _) = self
            .wake
            .wait_timeout_while(guard, timeout, |state| state.0 < self.total && !state.1)
            .unwrap_or_else(|e| e.into_inner());
        guard.0 == self.total && !guard.1
    }

    fn abort(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.1 = true;
        self.wake.notify_all();
    }
}

struct RendezvousGuard {
    rendezvous: Arc<Rendezvous>,
    arrived: bool,
}

impl Drop for RendezvousGuard {
    fn drop(&mut self) {
        if !self.arrived {
            self.rendezvous.abort();
        }
    }
}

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

    let mut parent = spawn_nextest_parent(dir.path());
    let parent_pid = parent.id();

    let total_processes = 35usize;
    let atr_contenders = 10usize;
    let atr_budget = 3u32;
    let rendezvous = Rendezvous::new(total_processes);
    let efd_faulty_count = Arc::new(AtomicUsize::new(0));
    let atr_admitted_count = Arc::new(AtomicU32::new(0));
    let children: Arc<Mutex<Vec<Process>>> = Arc::new(Mutex::new(Vec::new()));

    std::thread::scope(|scope| {
        for idx in 0..total_processes {
            let dir_path = dir.path().to_path_buf();
            let url = url.clone();
            let run_id = run_id.clone();
            let rendezvous = Arc::clone(&rendezvous);
            let efd_faulty_count = Arc::clone(&efd_faulty_count);
            let atr_admitted_count = Arc::clone(&atr_admitted_count);
            let children = Arc::clone(&children);
            scope.spawn(move || {
                let mut guard = RendezvousGuard {
                    rendezvous: Arc::clone(&rendezvous),
                    arrived: false,
                };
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

                guard.arrived = true;
                assert!(
                    rendezvous.arrive(REPLY_TIMEOUT),
                    "not all agents bootstrapped within {REPLY_TIMEOUT:?}"
                );

                send(
                    &mut stdin,
                    Message::EfdCheck {
                        id: 1,
                        tests: vec![(("integration".to_string(), test_name.clone()), true)],
                        threshold: 30.0,
                    },
                );
                let faulty = match reply(&replies) {
                    Message::EfdChecked {
                        id: 1,
                        faulty: Some(faulty),
                    } => faulty,
                    other => panic!("expected EfdChecked(id=1, Some(_)), got {other:?}"),
                };
                if faulty {
                    efd_faulty_count.fetch_add(1, Ordering::SeqCst);
                }

                if idx < atr_contenders {
                    send(
                        &mut stdin,
                        Message::AtrAdmit {
                            id: 2,
                            test: ("integration".to_string(), test_name.clone()),
                            budget: atr_budget,
                        },
                    );
                    match reply(&replies) {
                        Message::AtrAdmitted {
                            id: 2,
                            admitted: Some(true),
                        } => {
                            atr_admitted_count.fetch_add(1, Ordering::SeqCst);
                        }
                        Message::AtrAdmitted {
                            id: 2,
                            admitted: Some(false),
                        } => {}
                        other => panic!("expected AtrAdmitted(id=2, Some(_)), got {other:?}"),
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

    let mut parent = spawn_nextest_parent(dir.path());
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

#[test]
fn nextest_workspace_with_submodule_shares_single_service_for_tests_and_containers() {
    let dir = TempDir::new("nextest-submodule-svc");
    let workspace = dir.path().join("workspace");
    let root_pkg = workspace.join("pkg-root");
    let sub_pkg = workspace.join("pkg-sub");
    std::fs::create_dir_all(&root_pkg).unwrap();
    std::fs::create_dir_all(&sub_pkg).unwrap();

    let init_repo = |path: &Path, remote: &str| {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(path)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["remote", "add", "origin", remote]);
        std::fs::write(path.join("README.md"), remote).unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-q", "--no-gpg-sign", "-m", "init"]);
    };

    init_repo(&workspace, "https://github.com/example/parent-repo.git");
    init_repo(&sub_pkg, "https://github.com/example/submodule-repo.git");

    let run_id = format!("abcdef0123456789-{:08x}", new_id() as u32);
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let url = serve(&recorded);

    let mut parent = spawn_nextest_parent(dir.path());
    let parent_pid = parent.id();

    let mut agents = Vec::new();
    // Run the submodule package first to prove even first-writer order cannot
    // leak the submodule's remote name into test or container spans.
    for (module, pkg_dir, test_name) in [("pkg-sub", &sub_pkg, "sub_test"), ("pkg-root", &root_pkg, "root_test")] {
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
    let test_events = recorded
        .events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("test"))
        .count();
    let session_events = recorded
        .events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("test_session_end"))
        .count();
    assert_eq!(test_events, 2, "both test events must be emitted");
    assert_eq!(session_events, 1, "one session event must be emitted");
    for event in &recorded.events {
        assert_eq!(
            event["content"]["service"].as_str(),
            Some("parent-repo"),
            "every test and container span must share the workspace service: {event}"
        );
    }
}

#[test]
fn nextest_attempt_to_fix_prior_failure_tracks_scheduled_test_across_attempts() {
    let dir = TempDir::new("nextest-atf-prior");
    let run_id = format!("0123456789fedcba-{:08x}", new_id() as u32);
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let url = serve(&recorded);

    let mut parent = spawn_nextest_parent(dir.path());
    let parent_pid = parent.id();

    let run_attempt = |test_name: &str, attempt: u32, total: u32, tm_enabled: bool, record: Option<TestRecord>| {
        let mut child = agent_command(dir.path(), dir.path(), &url, &run_id, "pkg", test_name, true)
            .env("DD_TEST_MANAGEMENT_ENABLED", if tm_enabled { "true" } else { "false" })
            .env("NEXTEST_ATTEMPT", attempt.to_string())
            .env("NEXTEST_TOTAL_ATTEMPTS", total.to_string())
            .spawn()
            .expect("agent starts");
        let mut stdin = child.stdin.take().unwrap();
        let replies = read_replies(child.stdout.take().unwrap());

        send(&mut stdin, Message::Hello(hello(dir.path(), "pkg", parent_pid)));
        let bootstrap = match reply(&replies) {
            Message::Bootstrap(b) => b,
            other => panic!("expected bootstrap, got {other:?}"),
        };
        if let Some(rec) = record {
            send(&mut stdin, Message::Test(rec));
        }
        send(&mut stdin, Message::Finish(Finish::default()));
        drop(stdin);
        assert!(matches!(reply(&replies), Message::Finished));
        (bootstrap, Process::new(child))
    };

    // Case 1: scheduled ATF test passes on attempt 1 (e.g., an extra test failed
    // and triggered the retry). Attempt 2 must observe prior_failure == false.
    let mut passing_atf = test_record("atf_passed");
    passing_atf.suite = "pkg".into();
    passing_atf
        .tags
        .insert("test.test_management.is_attempt_to_fix".into(), "true".into());
    let (b1, p1) = run_attempt("atf_passed", 1, 2, true, Some(passing_atf));
    assert!(!b1.runner_attempt.as_ref().unwrap().prior_failure);
    let (b2, p2) = run_attempt("atf_passed", 2, 2, true, None);
    assert!(
        !b2.runner_attempt.as_ref().unwrap().prior_failure,
        "scheduled ATF test that passed on attempt 1 must not have prior_failure set"
    );

    // Case 2: scheduled ATF test fails on attempt 1. Attempt 2 must observe
    // prior_failure == true.
    let mut failing_atf = test_record("atf_failed");
    failing_atf.suite = "pkg".into();
    failing_atf.tags.insert("test.status".into(), "fail".into());
    failing_atf
        .tags
        .insert("test.test_management.is_attempt_to_fix".into(), "true".into());
    failing_atf.outcome = Some(Status::Fail);
    let (b3, p3) = run_attempt("atf_failed", 1, 2, true, Some(failing_atf));
    assert!(!b3.runner_attempt.as_ref().unwrap().prior_failure);
    let (b4, p4) = run_attempt("atf_failed", 2, 2, true, None);
    assert!(
        b4.runner_attempt.as_ref().unwrap().prior_failure,
        "scheduled ATF test that failed on attempt 1 must have prior_failure set"
    );

    // Case 3: scheduled ATF test times out and nextest kills its agent before
    // recording a passing outcome. Attempt 2 must observe prior_failure == true.
    let mut killed_child = agent_command(dir.path(), dir.path(), &url, &run_id, "pkg", "atf_killed", true)
        .env("DD_TEST_MANAGEMENT_ENABLED", "true")
        .env("NEXTEST_ATTEMPT", "1")
        .env("NEXTEST_TOTAL_ATTEMPTS", "2")
        .spawn()
        .expect("agent starts");
    let mut killed_stdin = killed_child.stdin.take().unwrap();
    let killed_replies = read_replies(killed_child.stdout.take().unwrap());
    send(&mut killed_stdin, Message::Hello(hello(dir.path(), "pkg", parent_pid)));
    let b_killed = match reply(&killed_replies) {
        Message::Bootstrap(b) => b,
        other => panic!("expected bootstrap, got {other:?}"),
    };
    assert!(!b_killed.runner_attempt.as_ref().unwrap().prior_failure);
    let _ = killed_child.kill();
    let _ = killed_child.wait();
    drop(killed_stdin);

    let (b5, p5) = run_attempt("atf_killed", 2, 2, true, None);
    assert!(
        b5.runner_attempt.as_ref().unwrap().prior_failure,
        "scheduled ATF test whose attempt 1 agent was killed must have prior_failure set"
    );

    // Case 4: scheduled ATF test passes on attempt 1, then an extra test aborts
    // the process without sending `Finish` (leaving an incomplete journal).
    // Attempt 2 must still observe prior_failure == false.
    let mut aborted_child = agent_command(
        dir.path(),
        dir.path(),
        &url,
        &run_id,
        "pkg",
        "atf_passed_then_aborted",
        true,
    )
    .env("DD_TEST_MANAGEMENT_ENABLED", "true")
    .env("NEXTEST_ATTEMPT", "1")
    .env("NEXTEST_TOTAL_ATTEMPTS", "2")
    .spawn()
    .expect("agent starts");
    let mut aborted_stdin = aborted_child.stdin.take().unwrap();
    let aborted_replies = read_replies(aborted_child.stdout.take().unwrap());
    send(&mut aborted_stdin, Message::Hello(hello(dir.path(), "pkg", parent_pid)));
    let b_aborted = match reply(&aborted_replies) {
        Message::Bootstrap(b) => b,
        other => panic!("expected bootstrap, got {other:?}"),
    };
    assert!(!b_aborted.runner_attempt.as_ref().unwrap().prior_failure);
    let mut passed_before_abort = test_record("atf_passed_then_aborted");
    passed_before_abort.suite = "pkg".into();
    passed_before_abort
        .tags
        .insert("test.test_management.is_attempt_to_fix".into(), "true".into());
    send(&mut aborted_stdin, Message::Test(passed_before_abort));
    // Close stdin without `Finish` so the agent records an incomplete journal.
    drop(aborted_stdin);
    let aborted_status = wait_for_exit(&mut aborted_child, EXIT_TIMEOUT);
    assert!(aborted_status.success(), "aborted agent exited with {aborted_status}");

    let (b6, p6) = run_attempt("atf_passed_then_aborted", 2, 2, true, None);
    assert!(
        !b6.runner_attempt.as_ref().unwrap().prior_failure,
        "scheduled ATF test that passed before an extra test aborted must not have prior_failure set"
    );

    // Case 5: non-ATF retry (either Test Management disabled or test not marked
    // attempt_to_fix) skips prior-attempt lookup and keeps prior_failure == false.
    let (b7, p7) = run_attempt("non_atf_test", 2, 2, false, None);
    assert!(!b7.runner_attempt.as_ref().unwrap().prior_failure);
    let (b8, p8) = run_attempt("non_atf_test", 2, 2, true, None);
    assert!(!b8.runner_attempt.as_ref().unwrap().prior_failure);

    parent.stop();
    for mut p in [p1, p2, p3, p4, p5, p6, p7, p8] {
        let status = wait_for_exit(p.child(), EXIT_TIMEOUT);
        assert!(status.success(), "agent exited with {status}");
    }
}

#[test]
fn nextest_attempt_to_fix_preserves_pass_when_test_management_recovers() {
    let dir = TempDir::new("nextest-atf-tm-recover");
    let run_id = format!("0123456789abcdef-{:08x}", new_id() as u32);
    let recorded = Arc::new(Mutex::new(Recorded {
        fail_test_management: true,
        ..Recorded::default()
    }));
    let url = serve(&recorded);

    let mut parent = spawn_nextest_parent(dir.path());
    let parent_pid = parent.id();

    let run_attempt = |test_name: &str, attempt: u32, total: u32, records: Vec<TestRecord>| {
        let mut child = agent_command(dir.path(), dir.path(), &url, &run_id, "pkg", test_name, true)
            .env("DD_TEST_MANAGEMENT_ENABLED", "true")
            .env("NEXTEST_ATTEMPT", attempt.to_string())
            .env("NEXTEST_TOTAL_ATTEMPTS", total.to_string())
            .spawn()
            .expect("agent starts");
        let mut stdin = child.stdin.take().unwrap();
        let replies = read_replies(child.stdout.take().unwrap());

        send(&mut stdin, Message::Hello(hello(dir.path(), "pkg", parent_pid)));
        let bootstrap = match reply(&replies) {
            Message::Bootstrap(b) => b,
            other => panic!("expected bootstrap, got {other:?}"),
        };
        for rec in records {
            send(&mut stdin, Message::Test(rec));
        }
        send(&mut stdin, Message::Finish(Finish::default()));
        drop(stdin);
        assert!(matches!(reply(&replies), Message::Finished));
        (bootstrap, Process::new(child))
    };

    // Attempt 1: Test Management is unavailable, so the scheduled test runs in
    // normal mode (no Attempt to Fix tag) and passes while an extra test fails
    // and triggers a nextest retry.
    let mut normal_pass = test_record("atf_tm_recovered");
    normal_pass.suite = "pkg".into();
    let mut extra_fail = test_record("extra_test");
    extra_fail.suite = "pkg".into();
    extra_fail.tags.insert("test.status".into(), "fail".into());
    extra_fail.outcome = Some(Status::Fail);
    let (b1, p1) = run_attempt("atf_tm_recovered", 1, 2, vec![normal_pass, extra_fail]);
    assert!(
        b1.test_management.is_none(),
        "Test Management must be unavailable on attempt 1"
    );
    assert!(!b1.runner_attempt.as_ref().unwrap().prior_failure);

    // Also verify a scheduled test that fails while Test Management is
    // unavailable still reports prior_failure == true once Test Management
    // recovers.
    let mut normal_fail = test_record("atf_tm_recovered_failed");
    normal_fail.suite = "pkg".into();
    normal_fail.tags.insert("test.status".into(), "fail".into());
    normal_fail.outcome = Some(Status::Fail);
    let (b2, p2) = run_attempt("atf_tm_recovered_failed", 1, 2, vec![normal_fail]);
    assert!(b2.test_management.is_none());

    // Attempt 2: Test Management recovers and marks both tests as Attempt to Fix.
    recorded.lock().unwrap().fail_test_management = false;

    let (b3, p3) = run_attempt("atf_tm_recovered", 2, 2, Vec::new());
    assert!(
        b3.test_management
            .as_ref()
            .and_then(|tm| tm.tests.get(&("pkg".into(), "atf_tm_recovered".into())))
            .is_some_and(|props| props.attempt_to_fix),
        "Test Management must recover with Attempt to Fix on attempt 2"
    );
    assert!(
        !b3.runner_attempt.as_ref().unwrap().prior_failure,
        "scheduled test that passed while Test Management was unavailable must not have prior_failure set"
    );

    let (b4, p4) = run_attempt("atf_tm_recovered_failed", 2, 2, Vec::new());
    assert!(
        b4.runner_attempt.as_ref().unwrap().prior_failure,
        "scheduled test that failed while Test Management was unavailable must have prior_failure set"
    );

    parent.stop();
    for mut p in [p1, p2, p3, p4] {
        let status = wait_for_exit(p.child(), EXIT_TIMEOUT);
        assert!(status.success(), "agent exited with {status}");
    }
}

#[test]
fn nextest_atr_recovered_pass_preserved_when_test_management_recovers() {
    let dir = TempDir::new("nextest-atr-tm-recover");
    let run_id = format!("1122334455667788-{:08x}", new_id() as u32);
    let recorded = Arc::new(Mutex::new(Recorded {
        fail_test_management: true,
        ..Recorded::default()
    }));
    let url = serve(&recorded);

    let mut parent = spawn_nextest_parent(dir.path());
    let parent_pid = parent.id();

    let run_attempt = |test_name: &str, attempt: u32, total: u32, records: Vec<TestRecord>| {
        let mut child = agent_command(dir.path(), dir.path(), &url, &run_id, "pkg", test_name, true)
            .env("DD_TEST_MANAGEMENT_ENABLED", "true")
            .env("NEXTEST_ATTEMPT", attempt.to_string())
            .env("NEXTEST_TOTAL_ATTEMPTS", total.to_string())
            .spawn()
            .expect("agent starts");
        let mut stdin = child.stdin.take().unwrap();
        let replies = read_replies(child.stdout.take().unwrap());

        send(&mut stdin, Message::Hello(hello(dir.path(), "pkg", parent_pid)));
        let bootstrap = match reply(&replies) {
            Message::Bootstrap(b) => b,
            other => panic!("expected bootstrap, got {other:?}"),
        };
        for rec in records {
            send(&mut stdin, Message::Test(rec));
        }
        send(&mut stdin, Message::Finish(Finish::default()));
        drop(stdin);
        assert!(matches!(reply(&replies), Message::Finished));
        (bootstrap, Process::new(child))
    };

    // Attempt 1: Test Management is unavailable. The scheduled test fails its
    // first execution (intermediate ATR record with outcome == None), then
    // recovers on its ATR retry (outcome == Some(Status::Pass)). An extra test
    // fails and causes nextest to schedule attempt 2.
    let mut atr_initial_fail = test_record("atf_tm_recovered");
    atr_initial_fail.suite = "pkg".into();
    atr_initial_fail.tags.insert("test.status".into(), "fail".into());
    atr_initial_fail
        .tags
        .insert("test.failure_suppression_reason".into(), "auto_test_retry".into());
    atr_initial_fail.outcome = None;

    let mut atr_retry_pass = test_record("atf_tm_recovered");
    atr_retry_pass.suite = "pkg".into();
    atr_retry_pass.tags.insert("test.status".into(), "pass".into());
    atr_retry_pass.tags.insert("test.is_retry".into(), "true".into());
    atr_retry_pass
        .tags
        .insert("test.retry_reason".into(), "auto_test_retry".into());
    atr_retry_pass.outcome = Some(Status::Pass);

    let mut extra_fail = test_record("extra_test");
    extra_fail.suite = "pkg".into();
    extra_fail.tags.insert("test.status".into(), "fail".into());
    extra_fail.outcome = Some(Status::Fail);

    let (b1, p1) = run_attempt(
        "atf_tm_recovered",
        1,
        2,
        vec![atr_initial_fail, atr_retry_pass, extra_fail],
    );
    assert!(
        b1.test_management.is_none(),
        "Test Management must be unavailable on attempt 1"
    );

    // Attempt 2: Test Management recovers and marks the test as Attempt to Fix.
    recorded.lock().unwrap().fail_test_management = false;

    let (b2, p2) = run_attempt("atf_tm_recovered", 2, 2, Vec::new());
    assert!(
        b2.test_management
            .as_ref()
            .and_then(|tm| tm.tests.get(&("pkg".into(), "atf_tm_recovered".into())))
            .is_some_and(|props| props.attempt_to_fix),
        "Test Management must recover with Attempt to Fix on attempt 2"
    );
    assert!(
        !b2.runner_attempt.as_ref().unwrap().prior_failure,
        "scheduled test recovered by Auto Test Retries while Test Management was unavailable must not have prior_failure set"
    );

    parent.stop();
    for mut p in [p1, p2] {
        let status = wait_for_exit(p.child(), EXIT_TIMEOUT);
        assert!(status.success(), "agent exited with {status}");
    }
}

#[test]
fn nextest_efd_recovered_pass_preserved_in_atf_history() {
    let dir = TempDir::new("nextest-efd-atf-recover");
    let run_id = format!("2233445566778899-{:08x}", new_id() as u32);
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let url = serve(&recorded);

    let mut parent = spawn_nextest_parent(dir.path());
    let parent_pid = parent.id();

    let run_attempt = |test_name: &str, attempt: u32, total: u32, records: Vec<TestRecord>| {
        let mut child = agent_command(dir.path(), dir.path(), &url, &run_id, "pkg", test_name, true)
            .env("DD_TEST_MANAGEMENT_ENABLED", "true")
            .env("NEXTEST_ATTEMPT", attempt.to_string())
            .env("NEXTEST_TOTAL_ATTEMPTS", total.to_string())
            .spawn()
            .expect("agent starts");
        let mut stdin = child.stdin.take().unwrap();
        let replies = read_replies(child.stdout.take().unwrap());

        send(&mut stdin, Message::Hello(hello(dir.path(), "pkg", parent_pid)));
        let bootstrap = match reply(&replies) {
            Message::Bootstrap(b) => b,
            other => panic!("expected bootstrap, got {other:?}"),
        };
        for rec in records {
            send(&mut stdin, Message::Test(rec));
        }
        send(&mut stdin, Message::Finish(Finish::default()));
        drop(stdin);
        assert!(matches!(reply(&replies), Message::Finished));
        (bootstrap, Process::new(child))
    };

    // Attempt 1: Test Management is loaded with Attempt to Fix properties for
    // `atf_passed`, but because the test is new it runs under EFD. Its first
    // execution fails (intermediate record with outcome == None) and its EFD
    // retry passes (terminal record with outcome == Some(Status::Pass)). An
    // extra test fails and causes nextest to schedule attempt 2.
    let mut efd_initial_fail = test_record("atf_passed");
    efd_initial_fail.suite = "pkg".into();
    efd_initial_fail.tags.insert("test.is_new".into(), "true".into());
    efd_initial_fail.tags.insert("test.status".into(), "fail".into());
    efd_initial_fail
        .tags
        .insert("test.failure_suppression_reason".into(), "early_flake_detection".into());
    efd_initial_fail.outcome = None;

    let mut efd_retry_pass = test_record("atf_passed");
    efd_retry_pass.suite = "pkg".into();
    efd_retry_pass.tags.insert("test.is_new".into(), "true".into());
    efd_retry_pass.tags.insert("test.status".into(), "pass".into());
    efd_retry_pass.tags.insert("test.is_retry".into(), "true".into());
    efd_retry_pass
        .tags
        .insert("test.retry_reason".into(), "early_flake_detection".into());
    efd_retry_pass.outcome = Some(Status::Pass);

    let mut extra_fail = test_record("extra_test");
    extra_fail.suite = "pkg".into();
    extra_fail.tags.insert("test.status".into(), "fail".into());
    extra_fail.outcome = Some(Status::Fail);

    let (b1, p1) = run_attempt("atf_passed", 1, 2, vec![efd_initial_fail, efd_retry_pass, extra_fail]);
    assert!(
        b1.test_management
            .as_ref()
            .and_then(|tm| tm.tests.get(&("pkg".into(), "atf_passed".into())))
            .is_some_and(|props| props.attempt_to_fix),
        "Test Management must have Attempt to Fix properties loaded on attempt 1"
    );

    // Attempt 2: Even if EFD is later disabled and the test switches to
    // Attempt to Fix, attempt 1's EFD-recovered pass must not mark prior_failure.
    let (b2, p2) = run_attempt("atf_passed", 2, 2, Vec::new());
    assert!(
        !b2.runner_attempt.as_ref().unwrap().prior_failure,
        "scheduled test recovered by EFD on attempt 1 must not have prior_failure set on attempt 2"
    );

    parent.stop();
    for mut p in [p1, p2] {
        let status = wait_for_exit(p.child(), EXIT_TIMEOUT);
        assert!(status.success(), "agent exited with {status}");
    }
}

#[test]
fn nextest_skips_atf_outcome_writes_when_test_management_ineligible() {
    let dir = TempDir::new("nextest-tm-ineligible");
    let workspace = dir.path().join("workspace-no-git");
    std::fs::create_dir_all(&workspace).unwrap();
    let run_id = format!("1122334455667788-{:08x}", new_id() as u32);
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let url = serve(&recorded);

    let mut parent = spawn_nextest_parent(dir.path());
    let parent_pid = parent.id();

    let mut child = agent_command(dir.path(), &workspace, &url, &run_id, "pkg", "plain_pass", false)
        .env("DD_TEST_MANAGEMENT_ENABLED", "true")
        .env("NEXTEST_ATTEMPT", "1")
        .env("NEXTEST_TOTAL_ATTEMPTS", "2")
        .spawn()
        .expect("agent starts");
    let mut stdin = child.stdin.take().unwrap();
    let replies = read_replies(child.stdout.take().unwrap());

    send(&mut stdin, Message::Hello(hello(&workspace, "pkg", parent_pid)));
    let bootstrap = match reply(&replies) {
        Message::Bootstrap(b) => b,
        other => panic!("expected bootstrap, got {other:?}"),
    };
    assert!(bootstrap.shared_session, "agent must join the shared nextest run");
    assert!(
        bootstrap.test_management.is_none(),
        "Test Management must be ineligible without a repository URL"
    );

    let mut pass = test_record("plain_pass");
    pass.suite = "pkg".into();
    send(&mut stdin, Message::Test(pass));
    send(&mut stdin, Message::Finish(Finish::default()));
    drop(stdin);
    assert!(matches!(reply(&replies), Message::Finished));

    // While the parent is still alive, the shared run directory exists; verify
    // no ATF lock or outcome directory was created for an ineligible workspace.
    let nextest_root = dir.path().join("nextest");
    let run_dirs: Vec<PathBuf> = std::fs::read_dir(&nextest_root)
        .expect("nextest run root exists")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(run_dirs.len(), 1, "expected one shared nextest run directory");
    assert!(
        !run_dirs[0].join("atf").exists(),
        "atf/ outcome directory must not be created when Test Management is ineligible"
    );
    assert!(
        !run_dirs[0].join("atf.lock").exists(),
        "atf.lock must not be acquired when Test Management is ineligible"
    );

    parent.stop();
    let mut p = Process::new(child);
    let status = wait_for_exit(p.child(), EXIT_TIMEOUT);
    assert!(status.success(), "agent exited with {status}");
}

#[test]
fn nextest_workspace_without_root_git_preserves_package_git_for_test_management() {
    let dir = TempDir::new("nextest-nested-git-tm");
    let workspace = dir.path().join("workspace-no-git");
    let plain_pkg = workspace.join("pkg-plain");
    let nested_pkg = workspace.join("pkg-nested-git");
    std::fs::create_dir_all(&plain_pkg).unwrap();
    std::fs::create_dir_all(&nested_pkg).unwrap();

    // Only the nested package has a Git repo and remote; the workspace root does not.
    let run_git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(&nested_pkg)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["remote", "add", "origin", "https://github.com/example/nested-pkg.git"]);
    std::fs::write(nested_pkg.join("README.md"), "nested").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-q", "--no-gpg-sign", "-m", "init"]);

    let run_id = format!("1122334455667788-{:08x}", new_id() as u32);
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let url = serve(&recorded);

    let mut parent = spawn_nextest_parent(dir.path());
    let parent_pid = parent.id();

    let mut agents = Vec::new();
    let mut nested_bootstrap = None;
    for (module, pkg_dir, test_name) in [
        ("pkg-nested-git", &nested_pkg, "nested_test"),
        ("pkg-plain", &plain_pkg, "plain_test"),
    ] {
        let mut child = agent_command(dir.path(), &workspace, &url, &run_id, module, test_name, false)
            .current_dir(pkg_dir)
            .env("DD_TEST_MANAGEMENT_ENABLED", "true")
            .spawn()
            .expect("agent starts");
        let mut stdin = child.stdin.take().unwrap();
        let replies = read_replies(child.stdout.take().unwrap());

        send(&mut stdin, Message::Hello(hello(pkg_dir, module, parent_pid)));
        let bootstrap = match reply(&replies) {
            Message::Bootstrap(b) => b,
            other => panic!("expected bootstrap, got {other:?}"),
        };
        if module == "pkg-nested-git" {
            nested_bootstrap = Some(bootstrap);
        }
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

    let bootstrap = nested_bootstrap.expect("nested package bootstrap");
    assert!(
        bootstrap.test_management.is_some(),
        "nested package with a Git remote must still fetch Test Management properties"
    );

    let recorded = recorded.lock().unwrap();
    assert!(
        recorded
            .tm_repo_urls
            .iter()
            .any(|u| u == "https://github.com/example/nested-pkg.git"),
        "Test Management request must carry the nested package's repository_url: {:?}",
        recorded.tm_repo_urls
    );
    assert!(!recorded.events.is_empty());
    for event in &recorded.events {
        assert_eq!(
            event["content"]["service"].as_str(),
            Some("workspace-no-git"),
            "every event must still share the single workspace service: {event}"
        );
    }
}

#[test]
fn nextest_session_applies_runtime_tags_to_events_containers_and_requests() {
    let dir = TempDir::new("nextest-runtime-tags");
    let workspace = dir.path().join("ws-rt");
    let pkg = workspace.join("pkg");
    std::fs::create_dir_all(&pkg).unwrap();
    let cache = dir.path().join("cache");
    let run_id = format!("{:016x}", new_id());
    let recorded = Arc::new(Mutex::new(Recorded::default()));
    let intake = serve(&recorded);
    let mut parent = spawn_nextest_parent(dir.path());

    let runtime_tags = r#"{"os.platform":"nx-os","os.architecture":"nx-arch","os.version":"7.7.7","runtime.name":"nx-rustc","runtime.version":"88.0.0","runtime.vendor":"ignored"}"#;

    let mut command = Command::new(env!("CARGO_BIN_EXE_dd-test-wrapper"));
    for var in SCRUBBED_ENV_VARS {
        command.env_remove(var);
    }
    let mut child = command
        .arg("agent")
        .env("DD_API_KEY", "test-key")
        .env("DD_CIVISIBILITY_AGENTLESS_URL", &intake)
        .env("DD_INSTRUMENTATION_TELEMETRY_ENABLED", "false")
        .env("DD_TEST_READ_CACHE_DIR", &cache)
        .env("DD_TAGS", "os.version:from-dd-tags,runtime.version:from-dd-tags")
        .env("DD_TEST_OPTIMIZATION_RUNTIME_TAGS", runtime_tags)
        .env("NEXTEST_EXECUTION_MODE", "process-per-test")
        .env("NEXTEST_RUN_ID", &run_id)
        .env("NEXTEST_BINARY_ID", "pkg::integration")
        .env("NEXTEST_TEST_NAME", "test_one")
        .env("NEXTEST_WORKSPACE_ROOT", &workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let replies = read_replies(child.stdout.take().unwrap());
    send(&mut stdin, Message::Hello(hello(&pkg, "pkg", parent.id())));
    assert!(matches!(reply(&replies), Message::Bootstrap(_)));
    send(&mut stdin, Message::Test(test_record("test_one")));
    send(&mut stdin, Message::Finish(Finish::default()));
    drop(stdin);
    assert!(matches!(reply(&replies), Message::Finished));

    let mut agent = Process::new(child);
    parent.stop();
    let status = wait_for_exit(agent.child(), EXIT_TIMEOUT);
    assert!(status.success(), "agent exited with {status}");

    let recorded = recorded.lock().unwrap();
    let expected = [
        ("os.platform", "nx-os"),
        ("os.architecture", "nx-arch"),
        ("os.version", "7.7.7"),
        ("runtime.name", "nx-rustc"),
        ("runtime.version", "88.0.0"),
    ];

    assert!(!recorded.settings_requests.is_empty());
    assert!(!recorded.known_tests_requests.is_empty());
    for req in [&recorded.settings_requests[0], &recorded.known_tests_requests[0]] {
        let configurations = &req["data"]["attributes"]["configurations"];
        for (key, value) in expected {
            assert_eq!(configurations[key], value, "configurations[{key}]");
        }
        assert!(configurations.get("runtime.vendor").is_none());
    }

    for kind in ["test", "test_suite_end", "test_module_end", "test_session_end"] {
        let events: Vec<&Value> = recorded
            .events
            .iter()
            .filter(|e| e["type"].as_str() == Some(kind))
            .collect();
        assert!(!events.is_empty(), "expected {kind} event");
        for event in events {
            let meta = event["content"]["meta"].as_object().unwrap();
            for (key, value) in expected {
                assert_eq!(meta.get(key).and_then(Value::as_str), Some(value), "{kind} meta[{key}]");
            }
            assert!(!meta.contains_key("runtime.vendor"), "{kind}");
        }
    }
}

#[test]
fn nextest_session_preserves_package_scoped_runtime_tags_regardless_of_startup_order() {
    let override_json = r#"{"os.platform":"pkg-a-os","os.version":"9.9.9"}"#;

    for pkg_a_first in [true, false] {
        let dir = TempDir::new("nextest-pkg-runtime-tags");
        let workspace = dir.path().join("ws-pkg-rt");
        let pkg_a = workspace.join("pkg-a");
        let pkg_b = workspace.join("pkg-b");
        std::fs::create_dir_all(&pkg_a).unwrap();
        std::fs::create_dir_all(&pkg_b).unwrap();
        let cache = dir.path().join("cache");
        let run_id = format!("{:016x}", new_id());
        let recorded = Arc::new(Mutex::new(Recorded::default()));
        let intake = serve(&recorded);
        let mut parent = spawn_nextest_parent(dir.path());
        let parent_pid = parent.id();

        let order: Vec<(&str, &Path, &str, Option<&str>)> = if pkg_a_first {
            vec![
                ("pkg-a", &pkg_a, "test_a", Some(override_json)),
                ("pkg-b", &pkg_b, "test_b", None),
            ]
        } else {
            vec![
                ("pkg-b", &pkg_b, "test_b", None),
                ("pkg-a", &pkg_a, "test_a", Some(override_json)),
            ]
        };

        let mut agents = Vec::new();
        for (module, pkg_dir, test_name, runtime_tags) in order {
            let mut command = agent_command(&cache, &workspace, &intake, &run_id, module, test_name, false);
            command.current_dir(pkg_dir);
            if let Some(value) = runtime_tags {
                command.env("DD_TEST_OPTIMIZATION_RUNTIME_TAGS", value);
            }
            let mut child = command.spawn().expect("agent starts");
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

        let find_event = |kind: &str, module: Option<&str>| -> &Value {
            recorded
                .events
                .iter()
                .find(|e| {
                    e["type"].as_str() == Some(kind)
                        && module.is_none_or(|m| e["content"]["meta"]["test.module"].as_str() == Some(m))
                })
                .unwrap_or_else(|| panic!("missing {kind} for {module:?} (pkg_a_first={pkg_a_first})"))
        };

        let pkg_b_test_meta = find_event("test", Some("pkg-b"))["content"]["meta"]
            .as_object()
            .unwrap();
        let pkg_b_os_platform = pkg_b_test_meta
            .get("os.platform")
            .and_then(Value::as_str)
            .expect("pkg-b test must carry detected os.platform");
        assert_ne!(
            pkg_b_os_platform, "pkg-a-os",
            "pkg-b must keep its detected os.platform (pkg_a_first={pkg_a_first})"
        );
        let pkg_b_os_version = pkg_b_test_meta.get("os.version").and_then(Value::as_str);
        assert_ne!(
            pkg_b_os_version,
            Some("9.9.9"),
            "pkg-b must keep its detected os.version (pkg_a_first={pkg_a_first})"
        );
        let agreed_arch = pkg_b_test_meta
            .get("os.architecture")
            .and_then(Value::as_str)
            .expect("os.architecture");

        for kind in ["test", "test_suite_end", "test_module_end"] {
            let meta_a = find_event(kind, Some("pkg-a"))["content"]["meta"].as_object().unwrap();
            assert_eq!(
                meta_a.get("os.platform").and_then(Value::as_str),
                Some("pkg-a-os"),
                "{kind} pkg-a os.platform (pkg_a_first={pkg_a_first})"
            );
            assert_eq!(
                meta_a.get("os.version").and_then(Value::as_str),
                Some("9.9.9"),
                "{kind} pkg-a os.version (pkg_a_first={pkg_a_first})"
            );
            assert_eq!(meta_a.get("os.architecture").and_then(Value::as_str), Some(agreed_arch));
            assert_eq!(meta_a.get("runtime.name").and_then(Value::as_str), Some("rustc"));
            assert_eq!(meta_a.get("runtime.version").and_then(Value::as_str), Some("1.88.0"));

            let meta_b = find_event(kind, Some("pkg-b"))["content"]["meta"].as_object().unwrap();
            assert_eq!(
                meta_b.get("os.platform").and_then(Value::as_str),
                Some(pkg_b_os_platform),
                "{kind} pkg-b os.platform (pkg_a_first={pkg_a_first})"
            );
            assert_eq!(
                meta_b.get("os.version").and_then(Value::as_str),
                pkg_b_os_version,
                "{kind} pkg-b os.version (pkg_a_first={pkg_a_first})"
            );
            assert_eq!(meta_b.get("os.architecture").and_then(Value::as_str), Some(agreed_arch));
            assert_eq!(meta_b.get("runtime.name").and_then(Value::as_str), Some("rustc"));
            assert_eq!(meta_b.get("runtime.version").and_then(Value::as_str), Some("1.88.0"));
        }

        let session_meta = find_event("test_session_end", None)["content"]["meta"]
            .as_object()
            .unwrap();
        assert!(
            !session_meta.contains_key("os.platform"),
            "session must omit conflicting os.platform (pkg_a_first={pkg_a_first})"
        );
        assert!(
            !session_meta.contains_key("os.version"),
            "session must omit conflicting os.version (pkg_a_first={pkg_a_first})"
        );
        assert_eq!(
            session_meta.get("os.architecture").and_then(Value::as_str),
            Some(agreed_arch)
        );
        assert_eq!(session_meta.get("runtime.name").and_then(Value::as_str), Some("rustc"));
        assert_eq!(
            session_meta.get("runtime.version").and_then(Value::as_str),
            Some("1.88.0")
        );

        let settings_platforms: Vec<&str> = recorded
            .settings_requests
            .iter()
            .filter_map(|req| req["data"]["attributes"]["configurations"]["os.platform"].as_str())
            .collect();
        assert!(
            settings_platforms.contains(&"pkg-a-os") && settings_platforms.contains(&pkg_b_os_platform),
            "expected settings requests for both packages' configurations, got {settings_platforms:?}"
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

fn spawn_nextest_parent(dir: &Path) -> Process {
    let exe = std::env::current_exe().unwrap();
    let program = dir.join("cargo-nextest");
    // Hard-link avoids opening an O_WRONLY fd on the target binary, which
    // otherwise races with concurrent `fork()` calls in parallel tests on Linux
    // and fails `execve` with ETXTBSY (`ExecutableFileBusy`).
    if std::fs::hard_link(&exe, &program).is_err() {
        std::fs::copy(&exe, &program).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut command = Command::new(&program);
        command
            .args(["--exact", "nextest_parent_child", "--ignored", "--test-threads=1"])
            .env(FAKE_NEXTEST_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match command.spawn() {
            Ok(child) => return Process::new(child),
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("the fake nextest starts: {error:?}"),
        }
    }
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
    for var in SCRUBBED_ENV_VARS {
        command.env_remove(var);
    }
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
    settings_requests: Vec<Value>,
    known_tests_requests: Vec<Value>,
    tm_repo_urls: Vec<String>,
    fail_test_management: bool,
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
            if let Ok(req) = serde_json::from_slice::<Value>(&body) {
                recorded.lock().unwrap().settings_requests.push(req);
            }
            r#"{"data":{"attributes":{"flaky_test_retries_enabled":true,"known_tests_enabled":true,"early_flake_detection":{"enabled":true,"faulty_session_threshold":30,"slow_test_retries":{"5s":3}},"test_management":{"enabled":true,"attempt_to_fix_retries":5}}}}"#
                .to_string()
        }
        "/api/v2/ci/libraries/tests" => {
            if let Ok(req) = serde_json::from_slice::<Value>(&body) {
                recorded.lock().unwrap().known_tests_requests.push(req);
            }
            r#"{"data":{"attributes":{"tests":{"pkg":{"integration":["known"]}}}}}"#.to_string()
        }
        "/api/v2/test/libraries/test-management/tests" => {
            if recorded.lock().unwrap().fail_test_management {
                let _ = write!(
                    stream,
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                return;
            }
            if let Ok(req) = serde_json::from_slice::<Value>(&body) {
                if let Some(repo_url) = req["data"]["attributes"]["repository_url"].as_str() {
                    recorded.lock().unwrap().tm_repo_urls.push(repo_url.to_string());
                }
            }
            r#"{"data":{"attributes":{"modules":{"pkg":{"suites":{"pkg":{"tests":{"atf_passed":{"properties":{"attempt_to_fix":true}},"atf_failed":{"properties":{"attempt_to_fix":true}},"atf_killed":{"properties":{"attempt_to_fix":true}},"atf_passed_then_aborted":{"properties":{"attempt_to_fix":true}},"atf_tm_recovered":{"properties":{"attempt_to_fix":true}},"atf_tm_recovered_failed":{"properties":{"attempt_to_fix":true}}}}}},"pkg-nested-git":{"suites":{"integration":{"tests":{"nested_test":{"properties":{"quarantined":true}}}}}}}}}}"#
                .to_string()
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
