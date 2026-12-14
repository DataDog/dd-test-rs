// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::{AtomicUsize, Ordering};

pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

static FLAKY_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Fails the first `BASIC_FLAKY_FAILURES` calls (default 1) of the test.
///
/// A file named by `BASIC_FLAKY_COUNTER` counts the calls of every process that
/// runs the test, so a retry in a new process keeps counting. Without it, only
/// this process counts, plus the attempts a nextest retry already ran.
pub fn flaky() -> bool {
    let failures: usize = std::env::var("BASIC_FLAKY_FAILURES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    match std::env::var_os("BASIC_FLAKY_COUNTER") {
        Some(path) => {
            let seen: usize = std::fs::read_to_string(&path)
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let _ = std::fs::write(&path, (seen + 1).to_string());
            seen >= failures
        }
        None => {
            let earlier = std::env::var("NEXTEST_ATTEMPT")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .map_or(0, |attempt| attempt.saturating_sub(1));
            earlier + FLAKY_CALLS.fetch_add(1, Ordering::SeqCst) >= failures
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::OnceLock;

    #[test]
    fn passes() {
        assert_eq!(add(1, 2), 3);
    }

    #[test]
    #[should_panic]
    fn panics() {
        panic!("boom");
    }

    #[test]
    #[should_panic(expected = "boom")]
    fn panics_with_message() {
        panic!("big boom");
    }

    #[test]
    fn returns_ok() -> Result<(), String> {
        Ok(())
    }

    #[test]
    #[ignore = "not ready"]
    fn ignored() {}

    #[test]
    fn flaky_once() {
        assert!(flaky(), "flaky failure");
    }

    /// How many executions of `test` the file named by `BASIC_ATTEMPT_LOG` already has.
    fn attempts(test: &str) -> usize {
        let Some(path) = std::env::var_os("BASIC_ATTEMPT_LOG") else {
            return 0;
        };
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.split(' ').next() == Some(test))
            .count()
    }

    /// Logs this execution of `test` and returns how many there were, this one included.
    fn record(test: &str, fields: &str) -> usize {
        let attempt = attempts(test) + 1;
        if let Some(path) = std::env::var_os("BASIC_ATTEMPT_LOG") {
            let thread = std::thread::current().name().unwrap_or_default().to_string();
            let line = format!(
                "{test} attempt={attempt} pid={} thread={thread} {fields}",
                std::process::id()
            );
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            file.write_all(format!("{}\n", line.trim_end()).as_bytes()).unwrap();
        }
        attempt
    }

    /// Fails while this is one of the first `BASIC_FAIL_FIRST` executions (default 1).
    fn fails_first_executions(attempt: usize) {
        let failures: usize = std::env::var("BASIC_FAIL_FIRST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        assert!(attempt > failures, "fails the first {failures} executions");
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn process_probe() {
        record("tests::process_probe", "");
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn process_global_state() {
        static STATE: OnceLock<u32> = OnceLock::new();
        let state = *STATE.get_or_init(std::process::id);
        let attempt = record("tests::process_global_state", &format!("once={state}"));
        fails_first_executions(attempt);
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn spawns_its_own_binary() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&output.stdout).contains("tests::spawns_its_own_binary");
        let attempt = record(
            "tests::spawns_its_own_binary",
            &format!("child={:?} listed={listed}", output.status.code()),
        );
        assert!(listed, "a new process lists the test");
        fails_first_executions(attempt);
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn retry_environment() {
        let internal: Vec<&str> = [
            "DD_TEST_INTERNAL_RETRY_TEST",
            "DD_TEST_INTERNAL_RETRY_OCCURRENCE",
            "DD_TEST_INTERNAL_RETRY_RESULT",
        ]
        .into_iter()
        .filter(|name| std::env::var_os(name).is_some())
        .collect();
        let fields = format!(
            "internal={} probe={} tags={}",
            if internal.is_empty() {
                "none".to_string()
            } else {
                internal.join("+")
            },
            std::env::var("BASIC_ENV_PROBE").unwrap_or_default(),
            std::env::var("DD_TAGS").unwrap_or_default(),
        );
        let attempt = record("tests::retry_environment", &fields);
        fails_first_executions(attempt);
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn retry_starts_with_the_environment_of_the_run() {
        const KEPT: &str = "DD_TEST_E2E_ENV_KEEP";
        const REMOVED: &str = "DD_TEST_E2E_ENV_REMOVE";
        const ADDED: &str = "DD_TEST_E2E_ENV_ADDED";
        let attempt = record("tests::retry_starts_with_the_environment_of_the_run", "");
        if attempt == 1 {
            std::env::set_var(KEPT, "mutated");
            std::env::remove_var(REMOVED);
            std::env::set_var(ADDED, "leaked");
            panic!("the first execution changes the environment of the process");
        }
        assert_eq!(std::env::var(KEPT).as_deref(), Ok("original"));
        assert_eq!(std::env::var(REMOVED).as_deref(), Ok("present"));
        assert_eq!(std::env::var(ADDED), Err(std::env::VarError::NotPresent));
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    #[should_panic(expected = "big boom")]
    fn panics_as_expected() {
        record("tests::panics_as_expected", "");
        panic!("big boom");
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    #[should_panic(expected = "big boom")]
    fn panics_with_another_message() {
        record("tests::panics_with_another_message", "");
        panic!("small boom");
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    #[should_panic(expected = "late-needle")]
    fn panics_with_a_late_needle() {
        let attempt = record("tests::panics_with_a_late_needle", "");
        if attempt > 1 {
            panic!("{}late-needle", "x".repeat(17 << 20));
        }
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    #[should_panic]
    fn does_not_panic() {
        record("tests::does_not_panic", "");
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    #[should_panic]
    fn exits_instead_of_panicking() {
        let attempt = record("tests::exits_instead_of_panicking", "");
        if attempt > 1 {
            std::process::exit(0);
        }
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn exits_zero_on_retry() {
        let attempt = record("tests::exits_zero_on_retry", "");
        if attempt > 1 {
            std::process::exit(0);
        }
        fails_first_executions(attempt);
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn exits_one_on_retry() {
        let attempt = record("tests::exits_one_on_retry", "");
        if attempt > 1 {
            std::process::exit(1);
        }
        fails_first_executions(attempt);
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn aborts_on_retry() {
        let attempt = record("tests::aborts_on_retry", "");
        if attempt > 1 {
            std::process::abort();
        }
        fails_first_executions(attempt);
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn prints_on_every_execution() {
        let attempt = record("tests::prints_on_every_execution", "");
        println!("output-marker-{attempt}");
        fails_first_executions(attempt);
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn prints_without_a_newline_on_retry() {
        let attempt = record("tests::prints_without_a_newline_on_retry", "");
        if attempt > 1 {
            print!("unflushed-marker-{attempt}");
        }
        fails_first_executions(attempt);
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn holds_the_stderr_lock_on_retry() {
        let attempt = record("tests::holds_the_stderr_lock_on_retry", "");
        if attempt > 1 {
            let (held, is_held) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _lock = std::io::stderr().lock();
                held.send(()).unwrap();
                std::thread::park();
            });
            is_held.recv().unwrap();
        }
        fails_first_executions(attempt);
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn holds_the_stdout_lock_on_retry() {
        let attempt = record("tests::holds_the_stdout_lock_on_retry", "");
        if attempt > 1 {
            let (held, is_held) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _lock = std::io::stdout().lock();
                held.send(()).unwrap();
                std::thread::park();
            });
            is_held.recv().unwrap();
        }
        fails_first_executions(attempt);
    }

    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn keeps_the_arguments() {
        let args = std::env::args().skip(1).collect::<Vec<_>>().join("+");
        let attempt = record("tests::keeps_the_arguments", &format!("args={args}"));
        fails_first_executions(attempt);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "run by the end-to-end tests"]
    fn leaves_a_grandchild_running() {
        let grandchild = (attempts("tests::leaves_a_grandchild_running") > 0).then(|| {
            let stop = std::env::var("BASIC_GRANDCHILD_STOP").unwrap();
            let ready = std::env::var("BASIC_GRANDCHILD_READY").unwrap();
            let child = std::process::Command::new("sh")
                .arg("-c")
                .arg("i=0; : > \"$2\"; while [ ! -f \"$1\" ] && [ \"$i\" -lt 600 ]; do sleep 0.1; i=$((i+1)); done; rm -f \"$1\" \"$2\"")
                .arg("dd-test-grandchild")
                .arg(&stop)
                .arg(&ready)
                .stdout(std::process::Stdio::inherit())
                .stderr(std::process::Stdio::inherit())
                .spawn()
                .unwrap();
            let started = std::time::Instant::now();
            while !std::path::Path::new(&ready).exists() {
                assert!(
                    started.elapsed() < std::time::Duration::from_secs(5),
                    "the grandchild writes its ready file"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            child
        });
        let fields = match &grandchild {
            Some(child) => format!("grandchild={}", child.id()),
            None => "grandchild=none".to_string(),
        };
        let attempt = record("tests::leaves_a_grandchild_running", &fields);
        fails_first_executions(attempt);
    }

    mod nested {
        #[test]
        fn deep() {}
    }
}
