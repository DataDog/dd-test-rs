// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::backend::Backend;
use crate::ids::{new_id, now_nanos};
use crate::panic as panics;
use crate::protocol::{
    AutoTestRetries, Bootstrap, EarlyFlakeDetection, ErrorInfo, Finish, Hello, RunnerAttempt, Status, TestId,
    TestManagement, TestProperties, TestRecord,
};
use std::any::Any;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const DISABLED_SKIP_REASON: &str = "Flaky test is disabled by Datadog";
const EFD_MIN_NEW_TESTS_FOR_FAULTY: usize = 30;

pub type Payload = Box<dyn Any + Send>;
/// Result of one call of a libtest test function, as seen by `catch_unwind`.
pub type RawResult = Result<Result<(), String>, Payload>;

/// What a panic left behind, read on the thread that panicked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanicOutcome {
    /// The payload as text, or `Box<dyn Any>` when it is not a string.
    pub message: String,
    pub location: Option<String>,
    pub backtrace: Option<String>,
    /// The payload is not a string, so `#[should_panic(expected = ...)]` cannot match it.
    pub opaque: bool,
}

impl PanicOutcome {
    /// Reads the details the panic hook recorded on this thread. Only a test that does not
    /// expect a panic reports the stack of the panic, so the others do not format it.
    fn from_payload(payload: &(dyn Any + Send), stack: bool) -> PanicOutcome {
        let message = panics::payload_message(payload);
        let opaque = panics::payload_str(payload).is_none();
        let (location, backtrace) = match panics::take().filter(|details| details.message == message) {
            Some(details) => (details.location, stack.then(|| details.backtrace.to_string())),
            None => (None, None),
        };
        PanicOutcome {
            message,
            location,
            backtrace,
            opaque,
        }
    }

    fn text(&self) -> Option<&str> {
        match self.opaque {
            true => None,
            false => Some(&self.message),
        }
    }
}

/// How the process that ran a test body ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessExit {
    /// The `error.type` of the failure: `signal` or `exit`.
    pub kind: &'static str,
    pub message: String,
}

/// What one execution of a test body reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BodyOutcome {
    Ok,
    ReturnedError(String),
    Panicked(PanicOutcome),
    /// The process that ran the body ended: before it reported how the body went, or with an
    /// error after reporting an execution that passes for the test.
    Exited(ProcessExit),
}

impl BodyOutcome {
    /// Reads the outcome of a body that `catch_unwind` just returned on this thread.
    pub fn from_raw(raw: RawResult, should_panic: &ShouldPanic) -> BodyOutcome {
        match raw {
            Ok(Ok(())) => BodyOutcome::Ok,
            Ok(Err(message)) => BodyOutcome::ReturnedError(message),
            Err(payload) => BodyOutcome::Panicked(PanicOutcome::from_payload(
                payload.as_ref(),
                matches!(should_panic, ShouldPanic::No),
            )),
        }
    }
}

/// One execution of a test body, and when it ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptExecution {
    /// Start of the body, in nanoseconds since the Unix epoch.
    pub start: i64,
    pub duration: Duration,
    pub outcome: BodyOutcome,
}

impl AttemptExecution {
    pub fn in_process(should_panic: &ShouldPanic, run: impl FnOnce() -> RawResult) -> AttemptExecution {
        let capture_details = matches!(should_panic, ShouldPanic::No);
        let capture = panics::capture(capture_details);
        let start = now_nanos();
        let clock = Instant::now();
        let raw = run();
        let duration = clock.elapsed();
        drop(capture);
        if !capture_details && raw.is_err() {
            panics::clear();
        }
        AttemptExecution {
            start,
            duration,
            outcome: BodyOutcome::from_raw(raw, should_panic),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShouldPanic {
    No,
    Yes,
    YesWithMessage(String),
}

#[derive(Clone, Debug)]
pub struct TestInfo {
    pub suite: String,
    pub name: String,
    pub source_file: Option<String>,
    pub start_line: u32,
    pub end_line: u32,
    pub should_panic: ShouldPanic,
    /// libtest will not run the test in this invocation.
    pub ignored: bool,
    pub ignore_message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Run,
    Skip { reason: String, disabled: bool },
}

#[derive(Clone, Debug)]
pub struct TestPlan {
    pub id: TestId,
    pub is_new: bool,
    pub properties: TestProperties,
    pub action: Action,
}

#[derive(Default)]
struct Summary {
    retries: usize,
    quarantined_failures: usize,
    disabled: usize,
    attempt_to_fix_failures: usize,
}

pub struct Session {
    backend: Box<dyn Backend>,
    repo_root: Option<PathBuf>,
    runner_attempt: Option<RunnerAttempt>,
    shared_session: bool,
    auto_test_retries: Option<AutoTestRetries>,
    atr_admitted: AtomicU32,
    efd: Option<EarlyFlakeDetection>,
    efd_faulty: AtomicBool,
    test_management: Option<TestManagement>,
    pending: AtomicUsize,
    finished: AtomicBool,
    summary: Mutex<Summary>,
}

impl Session {
    pub fn start(hello: &Hello, backend: Box<dyn Backend>) -> Result<Session, String> {
        let bootstrap: Bootstrap = backend.bootstrap(hello)?;
        debug!("bootstrap: {bootstrap:?}");
        panics::install_hook();
        Ok(Session {
            repo_root: bootstrap.repo_root.map(PathBuf::from),
            runner_attempt: bootstrap.runner_attempt,
            shared_session: bootstrap.shared_session,
            atr_admitted: AtomicU32::new(0),
            auto_test_retries: bootstrap.auto_test_retries,
            efd: bootstrap.early_flake_detection,
            efd_faulty: AtomicBool::new(false),
            test_management: bootstrap.test_management,
            pending: AtomicUsize::new(0),
            finished: AtomicBool::new(false),
            summary: Mutex::new(Summary::default()),
            backend,
        })
    }

    pub fn repo_root(&self) -> Option<&std::path::Path> {
        self.repo_root.as_deref()
    }

    /// Decides how every selected test runs. `tests` must be the tests selected
    /// by the invocation's filters, including ignored ones.
    pub fn plan(&self, tests: &[TestInfo]) -> Vec<TestPlan> {
        let ids: Vec<TestId> = tests.iter().map(|t| (t.suite.clone(), t.name.clone())).collect();
        let mut new_tests: Vec<bool> = match &self.efd {
            Some(efd) => ids.iter().map(|id| !efd.known_tests.contains(id)).collect(),
            None => vec![false; ids.len()],
        };
        if let Some(efd) = &self.efd {
            let shared_faulty = if self.shared_session {
                let mut counted_total = 0usize;
                let mut counted_new = 0usize;
                for (id, &is_new) in ids.iter().zip(&new_tests) {
                    let is_runner_retry = self
                        .runner_attempt
                        .as_ref()
                        .is_some_and(|attempt| attempt.number > 1 && attempt.test == *id);
                    if !is_runner_retry {
                        counted_total += 1;
                        if is_new {
                            counted_new += 1;
                        }
                    }
                }
                self.backend
                    .efd_check(counted_total, counted_new, efd.faulty_session_threshold)
            } else {
                None
            };
            let faulty = match shared_faulty {
                Some(faulty) => {
                    if faulty {
                        debug!("early flake detection aborted: shared session exceeded faulty threshold");
                    }
                    faulty
                }
                None => {
                    let new_count = new_tests.iter().filter(|n| **n).count();
                    let percentage = new_count as f64 * 100.0 / ids.len().max(1) as f64;
                    let faulty = new_count > EFD_MIN_NEW_TESTS_FOR_FAULTY && percentage > efd.faulty_session_threshold;
                    if faulty {
                        debug!("early flake detection aborted: {new_count} new tests ({percentage:.1}%)");
                    }
                    faulty
                }
            };
            if faulty {
                self.efd_faulty.store(true, Ordering::Relaxed);
                new_tests.iter_mut().for_each(|n| *n = false);
            }
        }
        let plans: Vec<TestPlan> = tests
            .iter()
            .zip(ids)
            .zip(new_tests)
            .map(|((test, id), is_new)| {
                let properties = match &self.test_management {
                    Some(tm) if !is_new => tm.tests.get(&id).copied().unwrap_or_default(),
                    _ => TestProperties::default(),
                };
                let action = if test.ignored {
                    let reason = test.ignore_message.clone().unwrap_or_else(|| "ignored".to_string());
                    Action::Skip {
                        reason,
                        disabled: false,
                    }
                } else if properties.disabled && !properties.attempt_to_fix {
                    Action::Skip {
                        reason: DISABLED_SKIP_REASON.to_string(),
                        disabled: true,
                    }
                } else {
                    Action::Run
                };
                TestPlan {
                    id,
                    is_new,
                    properties,
                    action,
                }
            })
            .collect();
        let runnable = plans.iter().filter(|p| p.action == Action::Run).count();
        self.pending.store(runnable, Ordering::SeqCst);
        plans
    }

    /// Number of planned tests that have not finished running yet.
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }

    /// Whether any planned test can run more than once, so a run without retries does no retry
    /// setup.
    pub fn may_retry(&self, plans: &[TestPlan]) -> bool {
        self.auto_test_retries.is_some()
            || self.efd.is_some()
            || plans.iter().any(|plan| plan.properties.attempt_to_fix)
    }

    /// Marks one planned test as finished. Returns true for the last one.
    pub fn complete_one(&self) -> bool {
        self.pending.fetch_sub(1, Ordering::SeqCst) == 1
    }

    pub fn report_skip(&self, test: &TestInfo, plan: &TestPlan) {
        let Action::Skip { reason, disabled } = &plan.action else {
            return;
        };
        let mut record = self.record(test, plan, now_nanos());
        record.tags.insert("test.status".into(), "skip".into());
        record.tags.insert("test.skip_reason".into(), reason.clone());
        record.tags.insert("test.final_status".into(), "skip".into());
        record.outcome = Some(Status::Skip);
        if *disabled {
            self.summary.lock().unwrap_or_else(|e| e.into_inner()).disabled += 1;
        }
        self.backend.send(record);
    }

    /// Runs a planned test with every execution its features require and returns
    /// the result libtest should see. `attempt` runs one execution, numbered from 1.
    pub fn run(
        &self,
        test: &TestInfo,
        plan: &TestPlan,
        retryable: bool,
        attempt: &mut dyn FnMut(u32) -> AttemptExecution,
    ) -> RawResult {
        let props = plan.properties;
        let mode = match &self.test_management {
            Some(tm) if props.attempt_to_fix => Mode::AttemptToFix(tm.attempt_to_fix_retries),
            _ if plan.is_new => Mode::EarlyFlakeDetection,
            _ => Mode::Normal,
        };
        let quarantined = props.quarantined && !matches!(mode, Mode::AttemptToFix(_));
        let runner_attempt = self.runner_attempt.as_ref().filter(|attempt| attempt.test == plan.id);
        let runner_retry = runner_attempt.is_some_and(|attempt| attempt.number > 1);

        let mut executions = 0u32;
        let mut any_pass = false;
        let mut any_fail = false;
        let mut efd_max_executions = 0u32;
        let mut atr_admitted = false;
        loop {
            panics::clear();
            executions += 1;
            let executed = {
                let _capture = panics::capture(matches!(test.should_panic, ShouldPanic::No));
                attempt(executions)
            };
            let failure = classify(&test.should_panic, &executed.outcome);
            let passed = failure.is_none();
            any_pass |= passed;
            any_fail |= !passed;

            let retry = retryable
                && match mode {
                    Mode::AttemptToFix(retries) => passed && executions <= retries,
                    Mode::EarlyFlakeDetection => {
                        if executions == 1 {
                            efd_max_executions = self.efd_executions(executed.duration);
                        }
                        executions < efd_max_executions && !(any_pass && any_fail)
                    }
                    Mode::Normal => match self.auto_test_retries {
                        Some(atr) if !passed && atr.retries > 0 => {
                            if executions == 1 {
                                atr_admitted = self.admit_auto_test_retry(atr.budget);
                            }
                            atr_admitted && executions <= atr.retries
                        }
                        _ => false,
                    },
                };

            let mut record = self.record(test, plan, executed.start);
            record.duration = executed.duration.as_nanos() as i64;
            let tags = &mut record.tags;
            tags.insert("test.status".into(), if passed { "pass" } else { "fail" }.into());
            if executions > 1 {
                tags.insert("test.is_retry".into(), "true".into());
                tags.insert("test.retry_reason".into(), mode.retry_reason().into());
            } else if runner_retry {
                tags.insert("test.is_retry".into(), "true".into());
                tags.insert("test.retry_reason".into(), EXTERNAL_RETRY_REASON.into());
            }
            if mode == Mode::EarlyFlakeDetection && executions == 1 && efd_max_executions == 0 {
                tags.insert("test.early_flake.abort_reason".into(), "slow".into());
            }
            if let Some(failure) = failure {
                if quarantined {
                    tags.insert("test.failure_suppression_reason".into(), "quarantine".into());
                } else if retry && mode == Mode::Normal {
                    tags.insert("test.failure_suppression_reason".into(), "auto_test_retry".into());
                } else if (retry || any_pass) && mode == Mode::EarlyFlakeDetection {
                    tags.insert("test.failure_suppression_reason".into(), "early_flake_detection".into());
                }
                record.error = Some(error_info(failure));
            }

            let verdict = match mode {
                // The runner retries only a failed attempt, so a retried Attempt to Fix
                // test already had a failing execution and cannot pass.
                Mode::AttemptToFix(_) => !any_fail && !runner_retry,
                _ => any_pass || quarantined,
            };
            let outcome = if verdict { Status::Pass } else { Status::Fail };
            let is_final = match runner_attempt {
                Some(attempt) => verdict || attempt.number >= attempt.total,
                None => true,
            };
            if !retry {
                let tags = &mut record.tags;
                if is_final && executions > 1 && !any_pass {
                    tags.insert("test.has_failed_all_retries".into(), "true".into());
                }
                if is_final && matches!(mode, Mode::AttemptToFix(_)) {
                    tags.insert("test.test_management.attempt_to_fix_passed".into(), verdict.to_string());
                }
                if is_final {
                    tags.insert("test.final_status".into(), outcome.as_str().into());
                }
                record.outcome = Some(outcome);
            }

            {
                let mut summary = self.summary.lock().unwrap_or_else(|e| e.into_inner());
                if executions > 1 {
                    summary.retries += 1;
                }
                if !retry && quarantined && any_fail && !any_pass {
                    summary.quarantined_failures += 1;
                }
                if !retry && matches!(mode, Mode::AttemptToFix(_)) && !verdict {
                    summary.attempt_to_fix_failures += 1;
                }
            }
            self.backend.send(record);

            if !retry {
                return libtest_result(verdict, &test.should_panic, &executed.outcome);
            }
        }
    }

    fn efd_executions(&self, duration: Duration) -> u32 {
        let Some(efd) = &self.efd else { return 0 };
        efd.buckets
            .iter()
            .find(|(bound, _)| duration < *bound)
            .map_or(0, |(_, executions)| *executions)
    }

    fn admit_auto_test_retry(&self, budget: u32) -> bool {
        if self.shared_session {
            if let Some(admitted) = self.backend.atr_admit(budget) {
                return admitted;
            }
        }
        self.atr_admitted.fetch_add(1, Ordering::SeqCst) < budget
    }

    fn record(&self, test: &TestInfo, plan: &TestPlan, start: i64) -> TestRecord {
        let mut tags = BTreeMap::new();
        if plan.is_new {
            tags.insert("test.is_new".to_string(), "true".to_string());
        }
        let props = plan.properties;
        if props.quarantined {
            tags.insert("test.test_management.is_quarantined".to_string(), "true".to_string());
        }
        if props.disabled {
            tags.insert("test.test_management.is_test_disabled".to_string(), "true".to_string());
        }
        if props.attempt_to_fix {
            tags.insert("test.test_management.is_attempt_to_fix".to_string(), "true".to_string());
        }
        TestRecord {
            trace_id: new_id(),
            span_id: new_id(),
            suite: test.suite.clone(),
            name: test.name.clone(),
            source_file: test.source_file.clone(),
            start_line: test.start_line,
            end_line: test.end_line,
            start,
            duration: 0,
            tags,
            error: None,
            outcome: None,
        }
    }

    /// Waits until the agent has handled every result. Only the first call has an effect.
    pub fn finish(&self) {
        if self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        self.backend.finish(Finish {
            efd_faulty: self.efd_faulty.load(Ordering::Relaxed),
        });
        print_summary(&self.summary.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Normal,
    EarlyFlakeDetection,
    AttemptToFix(u32),
}

/// The retry reason of an execution the outer runner retried.
const EXTERNAL_RETRY_REASON: &str = "external";

impl Mode {
    fn retry_reason(self) -> &'static str {
        match self {
            Mode::Normal => "auto_test_retry",
            Mode::EarlyFlakeDetection => "early_flake_detection",
            Mode::AttemptToFix(_) => "attempt_to_fix",
        }
    }
}

/// Why an execution failed, mirroring libtest's own result calculation.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Panicked(PanicOutcome),
    ReturnedError(String),
    DidNotPanic,
    WrongPanicMessage(String),
    /// The process that ran the body ended before it reported how the body went, or with an
    /// error after reporting an execution that passes for the test.
    ProcessExited(ProcessExit),
}

pub fn classify(should_panic: &ShouldPanic, outcome: &BodyOutcome) -> Option<Failure> {
    match (should_panic, outcome) {
        (_, BodyOutcome::Exited(exit)) => Some(Failure::ProcessExited(exit.clone())),
        (ShouldPanic::No, BodyOutcome::Ok) => None,
        (ShouldPanic::Yes, BodyOutcome::ReturnedError(_) | BodyOutcome::Panicked(_)) => None,
        (ShouldPanic::YesWithMessage(expected), BodyOutcome::Panicked(panic)) => match panic.text() {
            Some(message) if message.contains(expected.as_str()) => None,
            Some(message) => Some(Failure::WrongPanicMessage(format!(
                "panic did not contain expected string\n      panic message: {message:?}\n expected substring: {expected:?}"
            ))),
            None => Some(Failure::WrongPanicMessage(format!(
                "expected panic with string value,\n found non-string value\n     expected substring: {expected:?}"
            ))),
        },
        (ShouldPanic::YesWithMessage(expected), BodyOutcome::ReturnedError(message)) => match message.contains(expected.as_str()) {
            true => None,
            false => Some(Failure::WrongPanicMessage(format!(
                "panic did not contain expected string\n      panic message: {message:?}\n expected substring: {expected:?}"
            ))),
        },
        (_, BodyOutcome::Ok) => Some(Failure::DidNotPanic),
        (ShouldPanic::No, BodyOutcome::Panicked(panic)) => Some(Failure::Panicked(panic.clone())),
        (ShouldPanic::No, BodyOutcome::ReturnedError(message)) => Some(Failure::ReturnedError(message.clone())),
    }
}

/// The result to hand back to libtest so that it reports `pass` as the outcome.
pub fn libtest_result(pass: bool, should_panic: &ShouldPanic, outcome: &BodyOutcome) -> RawResult {
    if let (false, BodyOutcome::Exited(exit)) = (pass, outcome) {
        // The process that ran the body ended, so the failure has no message of its own.
        println!("{}", exit.message);
        if !matches!(should_panic, ShouldPanic::No) {
            // libtest passes a `#[should_panic]` test that panics, and a process that ended
            // reported no panic, so the test is reported as one that returned without panicking.
            return Ok(Ok(()));
        }
    }
    if classify(should_panic, outcome).is_none() == pass {
        return raw_result(outcome);
    }
    match (pass, should_panic) {
        (false, ShouldPanic::Yes | ShouldPanic::YesWithMessage(_)) => Ok(Ok(())),
        (true, ShouldPanic::No) => Ok(Ok(())),
        (true, ShouldPanic::Yes) => Err(Box::new("")),
        (true, ShouldPanic::YesWithMessage(expected)) => Err(Box::new(expected.clone())),
        (false, ShouldPanic::No) => Ok(Err("test failed".to_string())),
    }
}

/// A panic payload that is not a string, rebuilt from the report of a retry process.
struct NonStringPanic;

fn raw_result(outcome: &BodyOutcome) -> RawResult {
    match outcome {
        BodyOutcome::Ok => Ok(Ok(())),
        BodyOutcome::ReturnedError(message) => Ok(Err(message.clone())),
        BodyOutcome::Panicked(panic) => match panic.opaque {
            true => Err(Box::new(NonStringPanic)),
            false => Err(Box::new(panic.message.clone())),
        },
        BodyOutcome::Exited(exit) => Err(Box::new(exit.message.clone())),
    }
}

fn error_info(failure: Failure) -> ErrorInfo {
    let (kind, message, stack) = match failure {
        Failure::Panicked(panic) => {
            let stack = panic.backtrace.map(|backtrace| match panic.location {
                Some(location) => format!("panicked at {location}\n{backtrace}"),
                None => backtrace,
            });
            ("panic", panic.message, stack)
        }
        Failure::ReturnedError(message) => ("error", message, None),
        Failure::DidNotPanic => ("should_panic", "test did not panic as expected".to_string(), None),
        Failure::WrongPanicMessage(message) => ("should_panic", message, None),
        Failure::ProcessExited(exit) => (exit.kind, exit.message, None),
    };
    ErrorInfo {
        kind: kind.to_string(),
        message,
        stack,
    }
}

fn print_summary(summary: &Summary) {
    let mut parts = Vec::new();
    if summary.retries > 0 {
        parts.push(format!("{} retried executions", summary.retries));
    }
    if summary.quarantined_failures > 0 {
        parts.push(format!("{} quarantined failures ignored", summary.quarantined_failures));
    }
    if summary.disabled > 0 {
        parts.push(format!("{} disabled tests skipped", summary.disabled));
    }
    if summary.attempt_to_fix_failures > 0 {
        parts.push(format!(
            "{} attempt to fix tests failed",
            summary.attempt_to_fix_failures
        ));
    }
    if !parts.is_empty() {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "Datadog Test Optimization: {}", parts.join(", "));
    }
}

/// Splits a libtest name into Datadog suite and test names: the suite is the
/// crate-qualified module path and the test is the last path segment.
pub fn split_test_name(crate_name: &str, full_name: &str) -> (String, String) {
    match full_name.rsplit_once("::") {
        Some((path, name)) => (format!("{crate_name}::{path}"), name.to_string()),
        None => (crate_name.to_string(), full_name.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Hello;
    use std::sync::Arc;

    fn panic_with(message: &'static str) -> BodyOutcome {
        BodyOutcome::from_raw(Err(Box::new(message)), &ShouldPanic::No)
    }

    fn ran(raw: RawResult) -> AttemptExecution {
        AttemptExecution::in_process(&ShouldPanic::No, || raw)
    }

    #[test]
    fn classifies_like_libtest() {
        let msg = ShouldPanic::YesWithMessage("boom".into());
        assert_eq!(classify(&ShouldPanic::No, &BodyOutcome::Ok), None);
        assert!(matches!(
            classify(&ShouldPanic::No, &panic_with("x")),
            Some(Failure::Panicked(_))
        ));
        assert_eq!(
            classify(&ShouldPanic::No, &BodyOutcome::ReturnedError("e".into())),
            Some(Failure::ReturnedError("e".into()))
        );
        assert_eq!(classify(&ShouldPanic::Yes, &panic_with("x")), None);
        assert_eq!(
            classify(&ShouldPanic::Yes, &BodyOutcome::Ok),
            Some(Failure::DidNotPanic)
        );
        assert_eq!(classify(&msg, &panic_with("big boom")), None);
        assert_eq!(
            classify(&msg, &BodyOutcome::ReturnedError("boom!".into())),
            None,
            "a returned error is a payload for should_panic"
        );
        assert!(matches!(
            classify(&msg, &panic_with("bang")),
            Some(Failure::WrongPanicMessage(_))
        ));
        assert!(matches!(
            classify(&msg, &BodyOutcome::from_raw(Err(Box::new(1u8)), &msg)),
            Some(Failure::WrongPanicMessage(_))
        ));
    }

    #[test]
    fn libtest_result_matches_requested_outcome() {
        let cases = [
            ShouldPanic::No,
            ShouldPanic::Yes,
            ShouldPanic::YesWithMessage("boom".into()),
        ];
        for should_panic in &cases {
            for outcome in [
                BodyOutcome::Ok,
                panic_with("boom"),
                BodyOutcome::ReturnedError("e".into()),
            ] {
                for pass in [true, false] {
                    let result = libtest_result(pass, should_panic, &outcome);
                    let seen = BodyOutcome::from_raw(result, should_panic);
                    assert_eq!(
                        classify(should_panic, &seen).is_none(),
                        pass,
                        "{should_panic:?} {outcome:?} {pass}"
                    );
                }
            }
        }
    }

    fn exited(kind: &'static str) -> BodyOutcome {
        BodyOutcome::Exited(ProcessExit {
            kind,
            message: "the retry process was terminated by signal 6".into(),
        })
    }

    #[test]
    fn a_process_that_ended_never_satisfies_should_panic() {
        for should_panic in [
            ShouldPanic::No,
            ShouldPanic::Yes,
            ShouldPanic::YesWithMessage("boom".into()),
        ] {
            let failure = classify(&should_panic, &exited("signal"));
            assert_eq!(
                failure,
                Some(Failure::ProcessExited(ProcessExit {
                    kind: "signal",
                    message: "the retry process was terminated by signal 6".into(),
                })),
                "{should_panic:?}"
            );
            let error = error_info(failure.unwrap());
            assert_eq!(error.kind, "signal");
            assert_eq!(error.message, "the retry process was terminated by signal 6");
            assert_eq!(error.stack, None);
        }
    }

    #[test]
    fn a_process_that_ended_fails_libtest() {
        let failed: RawResult = libtest_result(false, &ShouldPanic::No, &exited("exit"));
        assert!(matches!(&failed, Err(payload) if panics::payload_str(payload.as_ref()).is_some()));
        for should_panic in [ShouldPanic::Yes, ShouldPanic::YesWithMessage("boom".into())] {
            let failed = libtest_result(false, &should_panic, &exited("signal"));
            assert!(
                matches!(&failed, Ok(Ok(()))),
                "libtest fails a should_panic test that returns without panicking"
            );
            assert!(
                classify(&should_panic, &BodyOutcome::from_raw(failed, &should_panic)).is_some(),
                "{should_panic:?}"
            );
        }
    }

    #[test]
    fn a_retry_that_ended_the_process_fails_the_test_through_libtest_result() {
        for should_panic in [
            ShouldPanic::No,
            ShouldPanic::Yes,
            ShouldPanic::YesWithMessage("boom".into()),
        ] {
            let recorder = Arc::new(Recorder::default());
            let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
            let mut test = info("crashes");
            test.should_panic = should_panic.clone();
            let plan = session.plan(std::slice::from_ref(&test)).remove(0);
            let result = session.run(&test, &plan, true, &mut |_| AttemptExecution {
                start: 1,
                duration: Duration::from_millis(1),
                outcome: exited("signal"),
            });
            let records = recorder.records.lock().unwrap();
            assert_eq!(records.len(), 1, "{should_panic:?}");
            let error = records[0].error.clone().unwrap();
            assert_eq!(error.kind, "signal", "{should_panic:?}");
            assert_eq!(error.message, "the retry process was terminated by signal 6");
            match should_panic {
                ShouldPanic::No => assert!(
                    matches!(&result, Err(payload) if panics::payload_str(payload.as_ref())
                        == Some("the retry process was terminated by signal 6")),
                    "{should_panic:?}"
                ),
                _ => assert!(
                    matches!(&result, Ok(Ok(()))),
                    "libtest fails a should_panic test that returns without panicking: {should_panic:?}"
                ),
            }
        }
    }

    #[test]
    fn splits_names_into_suite_and_test() {
        assert_eq!(
            split_test_name("bytes", "tests::nested::it"),
            ("bytes::tests::nested".into(), "it".into())
        );
        assert_eq!(
            split_test_name("test_buf", "fresh"),
            ("test_buf".into(), "fresh".into())
        );
    }

    #[derive(Default)]
    struct Recorder {
        bootstrap: Bootstrap,
        records: Mutex<Vec<TestRecord>>,
        finished: Mutex<Option<Finish>>,
    }

    impl Backend for Arc<Recorder> {
        fn bootstrap(&self, _: &Hello) -> Result<Bootstrap, String> {
            Ok(self.bootstrap.clone())
        }
        fn send(&self, record: TestRecord) {
            self.records.lock().unwrap().push(record);
        }
        fn finish(&self, finish: Finish) {
            *self.finished.lock().unwrap() = Some(finish);
        }
    }

    fn hello() -> Hello {
        Hello {
            module: "m".into(),
            crate_name: "c".into(),
            binary: "b".into(),
            rustc_version: "1".into(),
            library_version: "0".into(),
            command: "cargo test".into(),
            working_dir: ".".into(),
            parent_pid: None,
        }
    }

    fn info(name: &str) -> TestInfo {
        TestInfo {
            suite: "c".into(),
            name: name.into(),
            source_file: None,
            start_line: 1,
            end_line: 2,
            should_panic: ShouldPanic::No,
            ignored: false,
            ignore_message: None,
        }
    }

    fn retry_attempt(number: u32, total: u32) -> Bootstrap {
        attempt_of(number, total, "flaky")
    }

    /// A runner that scheduled `test` in this process, at the given attempt.
    fn attempt_of(number: u32, total: u32, test: &str) -> Bootstrap {
        Bootstrap {
            runner_attempt: Some(RunnerAttempt {
                number,
                total,
                test: ("c".to_string(), test.to_string()),
            }),
            ..Bootstrap::default()
        }
    }

    /// Runs one test, one execution per entry of `results`, and returns the records it reported.
    fn executions(bootstrap: Bootstrap, results: &[bool]) -> Vec<TestRecord> {
        let recorder = Arc::new(Recorder {
            bootstrap,
            ..Recorder::default()
        });
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let test = info("flaky");
        let plan = session.plan(std::slice::from_ref(&test)).remove(0);
        let mut calls = 0;
        let _ = session.run(&test, &plan, true, &mut |_| {
            let passed = results[calls];
            calls += 1;
            match passed {
                true => ran(Ok(Ok(()))),
                false => ran(Ok(Err("fails".into()))),
            }
        });
        let records = recorder.records.lock().unwrap().clone();
        records
    }

    #[test]
    fn auto_test_retries_stop_at_the_first_pass() {
        let recorder = Arc::new(Recorder {
            bootstrap: Bootstrap {
                auto_test_retries: Some(AutoTestRetries { retries: 5, budget: 10 }),
                ..Bootstrap::default()
            },
            ..Recorder::default()
        });
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let test = info("flaky");
        let plan = session.plan(std::slice::from_ref(&test)).remove(0);
        let mut calls = 0;
        let result = session.run(&test, &plan, true, &mut |_| {
            calls += 1;
            match calls {
                1 => ran(Ok(Err("first".into()))),
                _ => ran(Ok(Ok(()))),
            }
        });
        assert!(matches!(result, Ok(Ok(()))));
        session.finish();
        let records = recorder.records.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].tags["test.failure_suppression_reason"], "auto_test_retry");
        assert_eq!(records[0].outcome, None);
        assert_eq!(records[1].tags["test.retry_reason"], "auto_test_retry");
        assert_eq!(records[1].outcome, Some(Status::Pass));
        assert_ne!(records[0].trace_id, records[1].trace_id);
        assert_ne!(records[0].span_id, records[1].span_id);
        assert!(recorder.finished.lock().unwrap().is_some());
    }

    #[test]
    fn the_retry_budget_limits_the_tests_admitted_to_auto_test_retries() {
        let recorder = Arc::new(Recorder {
            bootstrap: Bootstrap {
                auto_test_retries: Some(AutoTestRetries { retries: 2, budget: 1 }),
                ..Bootstrap::default()
            },
            ..Recorder::default()
        });
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let tests = [info("first"), info("second")];
        let plans = session.plan(&tests);
        for (test, plan) in tests.iter().zip(&plans) {
            let result = session.run(test, plan, true, &mut |_| ran(Ok(Err("fails".into()))));
            assert!(matches!(result, Ok(Err(_))));
        }
        let records = recorder.records.lock().unwrap();
        let executions = |name: &str| records.iter().filter(|r| r.name == name).count();
        assert_eq!((executions("first"), executions("second")), (3, 1));
    }

    fn panic_error(attempt: &mut dyn FnMut(u32) -> AttemptExecution) -> ErrorInfo {
        let recorder = Arc::new(Recorder::default());
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let test = info("panics");
        let plan = session.plan(std::slice::from_ref(&test)).remove(0);
        let _ = session.run(&test, &plan, true, attempt);
        let records = recorder.records.lock().unwrap();
        records[0].error.clone().unwrap()
    }

    #[test]
    fn reports_the_panic_that_failed_the_test() {
        let error = panic_error(&mut |_| ran(std::panic::catch_unwind(|| panic!("boom {}", 1)).map(Ok)));
        assert_eq!(error.message, "boom 1");
        assert!(error.stack.unwrap().starts_with("panicked at "));
    }

    #[test]
    fn ignores_the_details_of_an_earlier_caught_panic() {
        let error = panic_error(&mut |_| {
            ran(std::panic::catch_unwind(|| {
                assert!(std::panic::catch_unwind(|| panic!("expected")).is_err());
                let child = std::thread::spawn(|| panic!("actual"));
                std::panic::resume_unwind(child.join().unwrap_err());
            })
            .map(Ok))
        });
        assert_eq!(error.message, "actual");
        assert_eq!(error.stack, None);
    }

    #[test]
    fn reports_an_opaque_panic_payload() {
        let error = panic_error(&mut |_| ran(std::panic::catch_unwind(|| std::panic::panic_any(7u8)).map(Ok)));
        assert_eq!(error.message, "Box<dyn Any>");
        assert!(error.stack.is_some());
    }

    #[test]
    fn should_panic_tests_do_not_capture_panic_backtraces() {
        panics::install_hook();
        let executed = AttemptExecution::in_process(&ShouldPanic::Yes, || {
            std::panic::catch_unwind(|| panic!("expected")).map(Ok)
        });
        assert_eq!(
            executed.outcome,
            BodyOutcome::Panicked(PanicOutcome {
                message: "expected".to_string(),
                location: None,
                backtrace: None,
                opaque: false,
            })
        );
        assert!(panics::take().is_none());
    }

    #[test]
    fn should_panic_in_process_attempt_clears_stale_panic_details() {
        panics::install_hook();
        let first = AttemptExecution::in_process(&ShouldPanic::No, || {
            let _ = std::panic::catch_unwind(|| panic!("same message"));
            Ok(Ok(()))
        });
        assert_eq!(first.outcome, BodyOutcome::Ok);

        let second = AttemptExecution::in_process(&ShouldPanic::Yes, || {
            std::panic::catch_unwind(|| panic!("same message")).map(Ok)
        });
        assert_eq!(
            second.outcome,
            BodyOutcome::Panicked(PanicOutcome {
                message: "same message".to_string(),
                location: None,
                backtrace: None,
                opaque: false,
            })
        );
        assert!(panics::take().is_none());
    }

    #[test]
    fn body_outcome_from_raw_does_not_reuse_stale_details_when_capture_is_off() {
        panics::install_hook();
        let first = AttemptExecution::in_process(&ShouldPanic::No, || {
            let _ = std::panic::catch_unwind(|| panic!("same message"));
            Ok(Ok(()))
        });
        assert_eq!(first.outcome, BodyOutcome::Ok);

        let raw = std::panic::catch_unwind(|| panic!("same message")).map(Ok);
        let outcome = BodyOutcome::from_raw(raw, &ShouldPanic::No);
        assert_eq!(
            outcome,
            BodyOutcome::Panicked(PanicOutcome {
                message: "same message".to_string(),
                location: None,
                backtrace: None,
                opaque: false,
            })
        );
        assert!(panics::take().is_none());
    }

    #[test]
    fn suppressed_early_flake_detection_failures_have_a_reason() {
        let recorder = Arc::new(Recorder {
            bootstrap: Bootstrap {
                early_flake_detection: Some(EarlyFlakeDetection {
                    buckets: vec![(Duration::from_secs(5), 3)],
                    faulty_session_threshold: 30.0,
                    known_tests: [("c".to_string(), "known".to_string())].into_iter().collect(),
                }),
                ..Bootstrap::default()
            },
            ..Recorder::default()
        });
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let tests = [info("fail_then_pass"), info("pass_then_fail"), info("always_fails")];
        let plans = session.plan(&tests);
        for (test, plan) in tests.iter().zip(&plans) {
            let mut calls = 0;
            let _ = session.run(test, plan, true, &mut |_| {
                calls += 1;
                match (test.name.as_str(), calls) {
                    ("fail_then_pass", 1) | ("pass_then_fail", 2) | ("always_fails", _) => ran(Ok(Err("fails".into()))),
                    _ => ran(Ok(Ok(()))),
                }
            });
        }
        let records = recorder.records.lock().unwrap();
        let reasons = |name: &str| -> Vec<Option<&str>> {
            records
                .iter()
                .filter(|r| r.name == name && r.error.is_some())
                .map(|r| r.tags.get("test.failure_suppression_reason").map(String::as_str))
                .collect()
        };
        assert_eq!(reasons("fail_then_pass"), [Some("early_flake_detection")]);
        assert_eq!(reasons("pass_then_fail"), [Some("early_flake_detection")]);
        assert_eq!(
            reasons("always_fails"),
            [Some("early_flake_detection"), Some("early_flake_detection"), None]
        );
    }

    #[test]
    fn faulty_sessions_disable_early_flake_detection() {
        let recorder = Arc::new(Recorder {
            bootstrap: Bootstrap {
                early_flake_detection: Some(EarlyFlakeDetection {
                    buckets: vec![(Duration::from_secs(5), 3)],
                    faulty_session_threshold: 30.0,
                    known_tests: [("c".to_string(), "known".to_string())].into_iter().collect(),
                }),
                ..Bootstrap::default()
            },
            ..Recorder::default()
        });
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let tests: Vec<TestInfo> = (0..31)
            .map(|i| info(&format!("new_{i}")))
            .chain([info("known")])
            .collect();
        assert!(session.plan(&tests).iter().all(|p| !p.is_new));
        session.finish();
        assert_eq!(*recorder.finished.lock().unwrap(), Some(Finish { efd_faulty: true }));

        let few: Vec<TestInfo> = vec![info("known"), info("new")];
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let plans = session.plan(&few);
        assert!(!plans[0].is_new && plans[1].is_new);
    }

    #[test]
    fn a_run_without_a_runner_finalizes_the_last_execution() {
        let bootstrap = Bootstrap {
            auto_test_retries: Some(AutoTestRetries { retries: 1, budget: 10 }),
            ..Bootstrap::default()
        };
        let records = executions(bootstrap, &[false, true]);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].tags.get("test.final_status"), None);
        assert_eq!(records[0].outcome, None);
        assert_eq!(records[1].tags["test.final_status"], "pass");
        assert_eq!(records[1].outcome, Some(Status::Pass));
    }

    #[test]
    fn a_failed_attempt_that_the_runner_retries_is_not_final() {
        let records = executions(retry_attempt(1, 3), &[false]);
        assert_eq!(records[0].tags["test.status"], "fail");
        assert_eq!(records[0].tags.get("test.final_status"), None);
        assert_eq!(records[0].tags.get("test.is_retry"), None);
        assert_eq!(records[0].tags.get("test.has_failed_all_retries"), None);
        assert_eq!(records[0].outcome, Some(Status::Fail));
    }

    #[test]
    fn a_passing_attempt_that_the_runner_retried_is_an_external_retry() {
        let records = executions(retry_attempt(2, 3), &[true]);
        assert_eq!(records[0].tags["test.status"], "pass");
        assert_eq!(records[0].tags["test.is_retry"], "true");
        assert_eq!(records[0].tags["test.retry_reason"], "external");
        assert_eq!(records[0].tags["test.final_status"], "pass");
    }

    #[test]
    fn the_last_attempt_that_the_runner_runs_is_final() {
        let records = executions(retry_attempt(3, 3), &[false]);
        assert_eq!(records[0].tags["test.is_retry"], "true");
        assert_eq!(records[0].tags["test.retry_reason"], "external");
        assert_eq!(records[0].tags["test.final_status"], "fail");
    }

    #[test]
    fn datadog_retries_inside_a_retried_attempt_keep_their_reason() {
        let bootstrap = |number| Bootstrap {
            auto_test_retries: Some(AutoTestRetries { retries: 1, budget: 10 }),
            ..retry_attempt(number, 3)
        };

        let passed = executions(bootstrap(2), &[false, true]);
        assert_eq!(passed.len(), 2);
        assert_eq!(passed[0].tags["test.retry_reason"], "external");
        assert_eq!(passed[0].tags.get("test.final_status"), None);
        assert_eq!(passed[1].tags["test.retry_reason"], "auto_test_retry");
        assert_eq!(passed[1].tags["test.final_status"], "pass");
        assert_eq!(passed[1].tags.get("test.has_failed_all_retries"), None);

        let retried = executions(bootstrap(1), &[false, false]);
        assert_eq!(retried.len(), 2);
        assert_eq!(retried[1].tags["test.retry_reason"], "auto_test_retry");
        assert_eq!(
            retried[1].tags.get("test.final_status"),
            None,
            "the runner retries the attempt"
        );
        assert_eq!(retried[1].tags.get("test.has_failed_all_retries"), None);

        let exhausted = executions(bootstrap(3), &[false, false]);
        assert_eq!(exhausted[1].tags["test.has_failed_all_retries"], "true");
        assert_eq!(exhausted[1].tags["test.final_status"], "fail");
    }

    #[test]
    fn a_suppressed_failure_is_final_on_the_attempt_that_reports_it() {
        let bootstrap = Bootstrap {
            test_management: Some(TestManagement {
                attempt_to_fix_retries: 0,
                tests: [(
                    ("c".to_string(), "flaky".to_string()),
                    TestProperties {
                        quarantined: true,
                        ..TestProperties::default()
                    },
                )]
                .into_iter()
                .collect(),
            }),
            ..retry_attempt(1, 3)
        };
        let records = executions(bootstrap, &[false]);
        assert_eq!(records[0].tags["test.failure_suppression_reason"], "quarantine");
        assert_eq!(records[0].tags["test.final_status"], "pass");
        assert_eq!(records[0].outcome, Some(Status::Pass));
    }

    #[test]
    fn attempt_to_fix_never_passes_on_an_attempt_that_the_runner_retried() {
        let properties = TestProperties {
            attempt_to_fix: true,
            ..TestProperties::default()
        };
        let bootstrap = |number, total| Bootstrap {
            test_management: Some(TestManagement {
                attempt_to_fix_retries: 1,
                tests: [(("c".to_string(), "flaky".to_string()), properties)]
                    .into_iter()
                    .collect(),
            }),
            ..attempt_of(number, total, "flaky")
        };

        let first = executions(bootstrap(1, 2), &[true, true]);
        assert_eq!(first[1].tags["test.test_management.attempt_to_fix_passed"], "true");
        assert_eq!(first[1].tags["test.final_status"], "pass");
        assert_eq!(first[1].outcome, Some(Status::Pass));

        let failed = executions(bootstrap(1, 2), &[false]);
        assert_eq!(
            failed[0].tags.get("test.test_management.attempt_to_fix_passed"),
            None,
            "attempt_to_fix_passed is emitted only on the final execution"
        );
        assert_eq!(
            failed[0].tags.get("test.final_status"),
            None,
            "nextest retries the failure"
        );
        assert_eq!(failed[0].outcome, Some(Status::Fail));

        // Intermediate runner retry (attempt 2 of 3) still passes its executions,
        // yet cannot pass Attempt to Fix because attempt 1 failed, and is not final.
        let middle = executions(bootstrap(2, 3), &[true, true]);
        assert_eq!(middle[1].tags.get("test.test_management.attempt_to_fix_passed"), None);
        assert_eq!(middle[1].tags.get("test.final_status"), None);
        assert_eq!(middle[1].outcome, Some(Status::Fail));

        // Final runner retry (attempt 2 of 2) passes its executions, yet must fail
        // both Attempt to Fix and the test result so tags and runner outcome agree.
        let recorder = Arc::new(Recorder {
            bootstrap: bootstrap(2, 2),
            ..Recorder::default()
        });
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let test = info("flaky");
        let plan = session.plan(std::slice::from_ref(&test)).remove(0);
        let result = session.run(&test, &plan, true, &mut |_| ran(Ok(Ok(()))));
        assert!(
            matches!(result, Ok(Err(_))),
            "a retried Attempt to Fix test must fail libtest even if the retry passes"
        );
        let retried = recorder.records.lock().unwrap();
        assert_eq!(retried[1].tags["test.test_management.attempt_to_fix_passed"], "false");
        assert_eq!(retried[1].tags["test.final_status"], "fail");
        assert_eq!(retried[1].outcome, Some(Status::Fail));
    }

    #[test]
    fn shared_session_coordinates_efd_and_atr_through_backend() {
        struct SharedBackend {
            bootstrap: Bootstrap,
            efd_calls: Mutex<Vec<(usize, usize, f64)>>,
            efd_faulty: AtomicBool,
            atr_calls: Mutex<Vec<u32>>,
            atr_admitted: AtomicU32,
            records: Mutex<Vec<TestRecord>>,
            finished: Mutex<Option<Finish>>,
        }

        impl Backend for Arc<SharedBackend> {
            fn bootstrap(&self, _: &Hello) -> Result<Bootstrap, String> {
                Ok(self.bootstrap.clone())
            }
            fn send(&self, record: TestRecord) {
                self.records.lock().unwrap().push(record);
            }
            fn finish(&self, finish: Finish) {
                *self.finished.lock().unwrap() = Some(finish);
            }
            fn efd_check(&self, total: usize, new: usize, threshold: f64) -> Option<bool> {
                self.efd_calls.lock().unwrap().push((total, new, threshold));
                Some(self.efd_faulty.load(Ordering::SeqCst))
            }
            fn atr_admit(&self, budget: u32) -> Option<bool> {
                self.atr_calls.lock().unwrap().push(budget);
                Some(self.atr_admitted.fetch_add(1, Ordering::SeqCst) < budget)
            }
        }

        // EFD faulty abort returned by shared backend disables EFD even when this
        // single process only plans 1 test.
        let shared = Arc::new(SharedBackend {
            bootstrap: Bootstrap {
                shared_session: true,
                early_flake_detection: Some(EarlyFlakeDetection {
                    buckets: vec![(Duration::from_secs(5), 3)],
                    faulty_session_threshold: 30.0,
                    known_tests: [("c".to_string(), "known".to_string())].into_iter().collect(),
                }),
                auto_test_retries: Some(AutoTestRetries { retries: 2, budget: 1 }),
                ..Bootstrap::default()
            },
            efd_calls: Mutex::new(Vec::new()),
            efd_faulty: AtomicBool::new(true),
            atr_calls: Mutex::new(Vec::new()),
            atr_admitted: AtomicU32::new(0),
            records: Mutex::new(Vec::new()),
            finished: Mutex::new(None),
        });
        let session = Session::start(&hello(), Box::new(Arc::clone(&shared))).unwrap();
        let test = info("fresh");
        let plans = session.plan(std::slice::from_ref(&test));
        assert!(!plans[0].is_new, "shared faulty session disables EFD");
        assert_eq!(*shared.efd_calls.lock().unwrap(), vec![(1, 1, 30.0)]);
        // First failure consumes the shared ATR budget of 1.
        let _ = session.run(&test, &plans[0], true, &mut |_| ran(Ok(Err("fails".into()))));
        // Second failure in another process sharing the same backend is denied.
        let session2 = Session::start(&hello(), Box::new(Arc::clone(&shared))).unwrap();
        let test2 = info("second");
        let plans2 = session2.plan(std::slice::from_ref(&test2));
        let _ = session2.run(&test2, &plans2[0], true, &mut |_| ran(Ok(Err("fails".into()))));
        session.finish();
        assert_eq!(*shared.finished.lock().unwrap(), Some(Finish { efd_faulty: true }));
        assert_eq!(*shared.atr_calls.lock().unwrap(), vec![1, 1]);
        let records = shared.records.lock().unwrap();
        let count = |name: &str| records.iter().filter(|r| r.name == name).count();
        assert_eq!((count("fresh"), count("second")), (3, 1));

        // Runner retries do not double-count EFD totals.
        let retry_backend = Arc::new(SharedBackend {
            bootstrap: Bootstrap {
                shared_session: true,
                early_flake_detection: Some(EarlyFlakeDetection {
                    buckets: vec![(Duration::from_secs(5), 3)],
                    faulty_session_threshold: 30.0,
                    known_tests: [("c".to_string(), "known".to_string())].into_iter().collect(),
                }),
                ..attempt_of(2, 3, "fresh")
            },
            efd_calls: Mutex::new(Vec::new()),
            efd_faulty: AtomicBool::new(false),
            atr_calls: Mutex::new(Vec::new()),
            atr_admitted: AtomicU32::new(0),
            records: Mutex::new(Vec::new()),
            finished: Mutex::new(None),
        });
        let retry_session = Session::start(&hello(), Box::new(Arc::clone(&retry_backend))).unwrap();
        let plans = retry_session.plan(std::slice::from_ref(&test));
        assert!(plans[0].is_new);
        assert_eq!(*retry_backend.efd_calls.lock().unwrap(), vec![(0, 0, 30.0)]);
    }

    #[test]
    fn a_test_the_runner_did_not_schedule_behaves_as_without_an_attempt() {
        for results in [&[true][..], &[false][..]] {
            let without = executions(Bootstrap::default(), results);
            let reported = executions(attempt_of(2, 3, "other"), results);
            assert_eq!(reported[0].tags, without[0].tags, "{results:?}");
            assert_eq!(reported[0].outcome, without[0].outcome, "{results:?}");
        }
    }

    #[test]
    fn each_execution_is_numbered_from_one() {
        let recorder = Arc::new(Recorder {
            bootstrap: Bootstrap {
                auto_test_retries: Some(AutoTestRetries { retries: 2, budget: 10 }),
                ..Bootstrap::default()
            },
            ..Recorder::default()
        });
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let test = info("flaky");
        let plan = session.plan(std::slice::from_ref(&test)).remove(0);
        let mut numbered = Vec::new();
        let result = session.run(&test, &plan, true, &mut |execution| {
            numbered.push(execution);
            ran(Ok(Err("fails".into())))
        });
        assert_eq!(numbered, [1, 2, 3]);
        assert!(matches!(result, Ok(Err(_))));
    }

    #[test]
    fn records_the_timing_of_the_execution() {
        let recorder = Arc::new(Recorder::default());
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let test = info("timed");
        let plan = session.plan(std::slice::from_ref(&test)).remove(0);
        let executed = AttemptExecution {
            start: 1_700_000_000_123_456_789,
            duration: Duration::from_nanos(4_500),
            outcome: BodyOutcome::Ok,
        };
        let _ = session.run(&test, &plan, true, &mut |_| executed.clone());
        let records = recorder.records.lock().unwrap();
        assert_eq!(
            records[0].start, 1_700_000_000_123_456_789,
            "the body decides the start"
        );
        assert_eq!(records[0].duration, 4_500, "the body decides the duration");
    }

    #[test]
    fn a_retry_that_ends_the_process_fails_the_test() {
        let recorder = Arc::new(Recorder {
            bootstrap: Bootstrap {
                auto_test_retries: Some(AutoTestRetries { retries: 1, budget: 10 }),
                ..Bootstrap::default()
            },
            ..Recorder::default()
        });
        let session = Session::start(&hello(), Box::new(Arc::clone(&recorder))).unwrap();
        let test = info("crashes");
        let plan = session.plan(std::slice::from_ref(&test)).remove(0);
        let mut calls = 0;
        let result = session.run(&test, &plan, true, &mut |_| {
            calls += 1;
            match calls {
                1 => ran(Ok(Err("fails".into()))),
                _ => AttemptExecution {
                    start: 1,
                    duration: Duration::from_millis(1),
                    outcome: exited("signal"),
                },
            }
        });
        assert!(result.is_err(), "the ended process fails the run");
        let records = recorder.records.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].tags["test.failure_suppression_reason"], "auto_test_retry");
        let error = records[1].error.clone().unwrap();
        assert_eq!(error.kind, "signal");
        assert_eq!(error.message, "the retry process was terminated by signal 6");
        assert_eq!(records[1].outcome, Some(Status::Fail));
        assert_eq!(records[1].tags["test.has_failed_all_retries"], "true");
    }
}
