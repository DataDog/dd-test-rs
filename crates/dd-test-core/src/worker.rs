// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Retries that run in a fresh process of the same test binary.
//!
//! The harness re-executes the binary with the variables below, runs the one
//! test they name, and writes the outcome to a file the parent created. A
//! process without those variables is an ordinary run, so the retry variables
//! are removed before any test code runs.

use crate::engine::{classify, AttemptExecution, BodyOutcome, PanicOutcome, ProcessExit, ShouldPanic};
use crate::ids::now_nanos;
use crate::json::{self, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ENV_TEST: &str = "DD_TEST_INTERNAL_RETRY_TEST";
const ENV_OCCURRENCE: &str = "DD_TEST_INTERNAL_RETRY_OCCURRENCE";
const ENV_RESULT: &str = "DD_TEST_INTERNAL_RETRY_RESULT";
const ENV_TRACE_ID: &str = "DD_TEST_INTERNAL_RETRY_TRACE_ID";
const ENV_SPAN_ID: &str = "DD_TEST_INTERNAL_RETRY_SPAN_ID";
const ENV_TRACE_AGENT_URL: &str = "DD_TEST_INTERNAL_RETRY_TRACE_AGENT_URL";
const ENV_VARS: [&str; 3] = [ENV_TEST, ENV_OCCURRENCE, ENV_RESULT];
const OPTIONAL_ENV_VARS: [&str; 3] = [ENV_TRACE_ID, ENV_SPAN_ID, ENV_TRACE_AGENT_URL];

/// Most bytes of a detail a report holds, before JSON escaping.
///
/// Escaping a control byte takes six bytes, so a message, a backtrace and a location at these
/// limits stay under `CAPTURE_LIMIT` once encoded.
const MAX_REPORT_MESSAGE: usize = 1024 * 1024;
const MAX_REPORT_BACKTRACE: usize = 1024 * 1024;
const MAX_REPORT_LOCATION: usize = 64 * 1024;
const MAX_REPORT_SMALL: usize = 64 * 1024;

/// One test, as the test binary lists it.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkerTask {
    /// The name libtest gives the test.
    pub test: String,
    /// Which test of that name to run, counting from 0 in binary order.
    pub occurrence: usize,
}

/// What a retry process was started to do.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkerJob {
    pub task: WorkerTask,
    /// The file the process writes its report to.
    pub result: PathBuf,
    /// Pre-generated test span IDs for correlating APM spans emitted during the retry.
    pub trace_context: Option<(u64, u64)>,
    /// Local APM trace receiver URL served by the parent's `dd-test-agent`.
    pub trace_agent_url: Option<String>,
}

/// Removes the variables that describe a retry job, and returns the job they describe.
///
/// An ordinary run has none of them, so this returns `None` and leaves its environment alone.
/// A run with only some of them, or with a value that is empty or does not parse, returns
/// `Err`: falling back to an ordinary run would report the whole suite as first executions.
pub fn take_from_env() -> Option<Result<WorkerJob, String>> {
    if ENV_VARS.iter().all(|key| std::env::var_os(key).is_none()) {
        return None;
    }
    let test = std::env::var(ENV_TEST).ok();
    let occurrence = std::env::var(ENV_OCCURRENCE).ok();
    let result = std::env::var_os(ENV_RESULT).map(PathBuf::from);
    let trace_id = std::env::var(ENV_TRACE_ID).ok().and_then(|v| v.parse::<u64>().ok());
    let span_id = std::env::var(ENV_SPAN_ID).ok().and_then(|v| v.parse::<u64>().ok());
    let trace_agent_url = std::env::var(ENV_TRACE_AGENT_URL).ok().filter(|v| !v.is_empty());
    for key in ENV_VARS.iter().chain(OPTIONAL_ENV_VARS.iter()) {
        if std::env::var_os(key).is_some() {
            std::env::remove_var(key);
        }
    }
    Some(read_job(
        test,
        occurrence,
        result,
        trace_id.zip(span_id),
        trace_agent_url,
    ))
}

fn read_job(
    test: Option<String>,
    occurrence: Option<String>,
    result: Option<PathBuf>,
    trace_context: Option<(u64, u64)>,
    trace_agent_url: Option<String>,
) -> Result<WorkerJob, String> {
    let test = test
        .filter(|test| !test.is_empty())
        .ok_or("the retry job names no test")?;
    let occurrence = occurrence.ok_or("the retry job names no occurrence")?;
    let occurrence = occurrence
        .parse()
        .map_err(|_| format!("the occurrence {occurrence:?} is not a number"))?;
    let result = result
        .filter(|result| !result.as_os_str().is_empty())
        .ok_or("the retry job names no result file")?;
    Ok(WorkerJob {
        task: WorkerTask { test, occurrence },
        result,
        trace_context,
        trace_agent_url,
    })
}

/// What a retry process reports about the execution it ran.
#[derive(Debug, PartialEq, Eq)]
pub enum WorkerReport {
    /// The process ran the test body and reports how it went.
    Completed {
        executed: AttemptExecution,
        /// The details no longer hold the text the test expects, and the body still had it.
        expected_matched: bool,
    },
    /// The process does not list the test the parent asked for.
    TestNotFound { test: String, occurrence: usize },
    /// The process could not start the test body.
    NotStarted(String),
}

impl WorkerReport {
    /// The report of one execution, cut down to the details a report holds.
    pub fn completed(executed: AttemptExecution, should_panic: &ShouldPanic) -> WorkerReport {
        let (executed, expected_matched) = bound_execution(executed, should_panic);
        WorkerReport::Completed {
            executed,
            expected_matched,
        }
    }

    pub fn write(&self, path: &Path) -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)
            .map_err(|error| format!("opening {}: {error}", path.display()))?;
        file.write_all(self.encode().as_bytes())
            .map_err(|error| format!("writing {}: {error}", path.display()))?;
        file.flush()
            .map_err(|error| format!("writing {}: {error}", path.display()))
    }

    pub fn encode(&self) -> String {
        let mut fields: Vec<(&str, Value)> = Vec::new();
        match self {
            WorkerReport::Completed {
                executed,
                expected_matched,
            } => {
                fields.push(("kind", Value::from("completed")));
                fields.push(("start", Value::from(executed.start.to_string())));
                fields.push(("duration_nanos", Value::from(executed.duration.as_nanos().to_string())));
                match &executed.outcome {
                    BodyOutcome::Ok => fields.push(("outcome", Value::from("ok"))),
                    BodyOutcome::ReturnedError(message) => {
                        fields.push(("outcome", Value::from("returned_error")));
                        fields.push(("message", message_field(message)));
                        push_expected(&mut fields, *expected_matched);
                    }
                    BodyOutcome::Panicked(panic) => {
                        fields.push(("outcome", Value::from("panicked")));
                        fields.push(("message", message_field(&panic.message)));
                        fields.push(("opaque", Value::from(panic.opaque)));
                        fields.push(("location", optional(panic.location.as_deref().map(bounded_location))));
                        fields.push(("backtrace", optional(panic.backtrace.as_deref().map(bounded_backtrace))));
                        push_expected(&mut fields, *expected_matched);
                    }
                    BodyOutcome::Exited(exit) => {
                        fields.push(("outcome", Value::from("exited")));
                        fields.push(("exit_kind", Value::from(exit.kind)));
                        fields.push(("message", message_field(&exit.message)));
                    }
                }
            }
            WorkerReport::TestNotFound { test, occurrence } => {
                fields.push(("kind", Value::from("test_not_found")));
                fields.push(("test", Value::from(truncate_prefix(test, MAX_REPORT_SMALL))));
                fields.push(("occurrence", Value::from(occurrence.to_string())));
            }
            WorkerReport::NotStarted(reason) => {
                fields.push(("kind", Value::from("not_started")));
                fields.push(("reason", Value::from(truncate_prefix(reason, MAX_REPORT_SMALL))));
            }
        }
        Value::object(fields).to_json()
    }

    pub fn decode(input: &str) -> Result<WorkerReport, String> {
        let value = json::parse(input)?;
        let fields = value.as_object().ok_or("the report is not a JSON object")?;
        let kind = text(fields, "kind")?;
        match kind.as_str() {
            "completed" => decode_completed(fields),
            "test_not_found" => {
                only(fields, &["kind", "test", "occurrence"])?;
                Ok(WorkerReport::TestNotFound {
                    test: text(fields, "test")?,
                    occurrence: decimal(fields, "occurrence")?,
                })
            }
            "not_started" => {
                only(fields, &["kind", "reason"])?;
                Ok(WorkerReport::NotStarted(text(fields, "reason")?))
            }
            other => Err(format!("unknown kind {other:?}")),
        }
    }
}

fn decode_completed(fields: &BTreeMap<String, Value>) -> Result<WorkerReport, String> {
    let start = decimal(fields, "start")?;
    let duration = decimal(fields, "duration_nanos")?;
    let outcome = text(fields, "outcome")?;
    let mut expected_matched = false;
    let outcome = match outcome.as_str() {
        "ok" => {
            only(fields, &["kind", "start", "duration_nanos", "outcome"])?;
            BodyOutcome::Ok
        }
        "returned_error" => {
            only(
                fields,
                &[
                    "kind",
                    "start",
                    "duration_nanos",
                    "outcome",
                    "message",
                    "expected_matched",
                ],
            )?;
            expected_matched = expected_flag(fields)?;
            BodyOutcome::ReturnedError(text(fields, "message")?)
        }
        "panicked" => {
            only(
                fields,
                &[
                    "kind",
                    "start",
                    "duration_nanos",
                    "outcome",
                    "message",
                    "opaque",
                    "location",
                    "backtrace",
                    "expected_matched",
                ],
            )?;
            expected_matched = expected_flag(fields)?;
            BodyOutcome::Panicked(PanicOutcome {
                message: text(fields, "message")?,
                opaque: flag(fields, "opaque")?,
                location: optional_text(fields, "location")?,
                backtrace: optional_text(fields, "backtrace")?,
            })
        }
        "exited" => {
            only(
                fields,
                &["kind", "start", "duration_nanos", "outcome", "exit_kind", "message"],
            )?;
            BodyOutcome::Exited(ProcessExit {
                kind: exit_kind(fields, "exit_kind")?,
                message: text(fields, "message")?,
            })
        }
        other => return Err(format!("unknown outcome {other:?}")),
    };
    Ok(WorkerReport::Completed {
        executed: AttemptExecution {
            start,
            duration: Duration::from_nanos(duration),
            outcome,
        },
        expected_matched,
    })
}

/// Whether the details dropped the text the test expects, `false` for a report that does not say.
fn expected_flag(fields: &BTreeMap<String, Value>) -> Result<bool, String> {
    match fields.contains_key("expected_matched") {
        true => flag(fields, "expected_matched"),
        false => Ok(false),
    }
}

/// Records that the details dropped the text the test expects, when they did.
fn push_expected(fields: &mut Vec<(&str, Value)>, expected_matched: bool) {
    if expected_matched {
        fields.push(("expected_matched", Value::from(true)));
    }
}

fn message_field(message: &str) -> Value {
    Value::from(truncate_prefix(message, MAX_REPORT_MESSAGE))
}

fn bounded_location(location: &str) -> &str {
    truncate_prefix(location, MAX_REPORT_LOCATION)
}

fn bounded_backtrace(backtrace: &str) -> &str {
    truncate_prefix(backtrace, MAX_REPORT_BACKTRACE)
}

/// The details a report holds, cut down to the bytes a report has room for.
fn bound_execution(mut executed: AttemptExecution, should_panic: &ShouldPanic) -> (AttemptExecution, bool) {
    let mut expected_matched = false;
    match &mut executed.outcome {
        BodyOutcome::Ok => {}
        BodyOutcome::ReturnedError(message) => {
            let (bound, matched) = bound_diagnostic_message(message, should_panic, MAX_REPORT_MESSAGE);
            expected_matched = matched;
            *message = bound;
        }
        BodyOutcome::Panicked(panic) => {
            let (bound, matched) = match panic.opaque {
                true => (truncate_prefix(&panic.message, MAX_REPORT_MESSAGE).to_string(), false),
                false => bound_diagnostic_message(&panic.message, should_panic, MAX_REPORT_MESSAGE),
            };
            expected_matched = matched;
            panic.message = bound;
            panic.location = panic
                .location
                .as_deref()
                .map(|location| bounded_location(location).to_string());
            panic.backtrace = panic
                .backtrace
                .as_deref()
                .map(|backtrace| bounded_backtrace(backtrace).to_string());
        }
        BodyOutcome::Exited(exit) => {
            exit.message = truncate_prefix(&exit.message, MAX_REPORT_MESSAGE).to_string();
        }
    }
    (executed, expected_matched)
}

/// The message to report, and whether it dropped the text the test expects because that text
/// alone did not fit in a report.
///
/// A message that holds the expected text keeps a window around it, so that the verdict of the
/// body survives the trip through the report file.
fn bound_diagnostic_message(message: &str, should_panic: &ShouldPanic, limit: usize) -> (String, bool) {
    if message.len() <= limit {
        return (message.to_string(), false);
    }
    let expected = match should_panic {
        ShouldPanic::No | ShouldPanic::Yes => return (truncate_prefix(message, limit).to_string(), false),
        ShouldPanic::YesWithMessage(expected) => expected,
    };
    let Some(position) = message.find(expected.as_str()) else {
        return (truncate_prefix(message, limit).to_string(), false);
    };
    if expected.len() > limit {
        return (truncate_prefix(message, limit).to_string(), true);
    }
    let end = position + expected.len();
    if end <= limit {
        return (truncate_prefix(message, limit).to_string(), false);
    }
    (
        message[ceil_char_boundary(message, end - limit)..end].to_string(),
        false,
    )
}

/// The first `limit` bytes of `text`, ending on a character boundary.
fn truncate_prefix(text: &str, limit: usize) -> &str {
    &text[..floor_char_boundary(text, limit)]
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn optional(value: Option<&str>) -> Value {
    value.map_or(Value::Null, Value::from)
}

/// Rejects fields the report does not define.
fn only(fields: &BTreeMap<String, Value>, allowed: &[&str]) -> Result<(), String> {
    match fields.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(unknown) => Err(format!("unexpected field {unknown:?}")),
        None => Ok(()),
    }
}

fn field<'a>(fields: &'a BTreeMap<String, Value>, key: &str) -> Result<&'a Value, String> {
    fields.get(key).ok_or_else(|| format!("missing field {key:?}"))
}

fn text(fields: &BTreeMap<String, Value>, key: &str) -> Result<String, String> {
    field(fields, key)?
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("field {key:?} is not a string"))
}

fn optional_text(fields: &BTreeMap<String, Value>, key: &str) -> Result<Option<String>, String> {
    match field(fields, key)? {
        Value::Null => Ok(None),
        value => value
            .as_str()
            .map(|text| Some(text.to_string()))
            .ok_or_else(|| format!("field {key:?} is not a string")),
    }
}

fn flag(fields: &BTreeMap<String, Value>, key: &str) -> Result<bool, String> {
    field(fields, key)?
        .as_bool()
        .ok_or_else(|| format!("field {key:?} is not a boolean"))
}

fn exit_kind(fields: &BTreeMap<String, Value>, key: &str) -> Result<&'static str, String> {
    match text(fields, key)?.as_str() {
        "signal" => Ok("signal"),
        "exit" => Ok("exit"),
        other => Err(format!("unknown exit kind {other:?}")),
    }
}

fn decimal<T: FromStr>(fields: &BTreeMap<String, Value>, key: &str) -> Result<T, String> {
    let text = text(fields, key)?;
    text.parse()
        .map_err(|_| format!("field {key:?} is not a decimal number"))
}

/// Why a retry could not run in a new process, so it runs in the test process instead.
#[derive(Clone, Debug)]
pub enum SpawnFallback {
    /// The path of the test binary.
    NoExecutable(String),
    /// The directory the tests run in.
    NoWorkingDirectory(String),
    /// A temporary file the retry needs.
    TempFile(String),
    /// The new process could not be started.
    Spawn(String),
    /// The new process does not list the test.
    TestNotFound { test: String, occurrence: usize },
    /// The new process could not start the test body.
    NotStarted(String),
}

impl std::fmt::Display for SpawnFallback {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnFallback::NoExecutable(error) => write!(formatter, "the path of the test binary is unknown: {error}"),
            SpawnFallback::NoWorkingDirectory(error) => {
                write!(formatter, "the working directory is unknown: {error}")
            }
            SpawnFallback::TempFile(error) => write!(formatter, "a temporary file is not available: {error}"),
            SpawnFallback::Spawn(error) => write!(formatter, "a new process could not be started: {error}"),
            SpawnFallback::TestNotFound { test, occurrence } => {
                write!(
                    formatter,
                    "{test} (occurrence {occurrence}) is not in the list of the new process"
                )
            }
            SpawnFallback::NotStarted(error) => {
                write!(formatter, "the test body could not start in a new process: {error}")
            }
        }
    }
}

/// The retries of one test, which run in new processes until one cannot start.
pub struct Retries {
    task: WorkerTask,
    nocapture: bool,
    runner: Arc<Result<RetryRunner, SpawnFallback>>,
    fallback: Option<SpawnFallback>,
}

impl Retries {
    pub fn new(runner: Arc<Result<RetryRunner, SpawnFallback>>, task: WorkerTask, nocapture: bool) -> Retries {
        Retries {
            task,
            nocapture,
            runner,
            fallback: None,
        }
    }

    /// Runs one execution in a new process. When it cannot, the retries of this test run in the
    /// test process from now on, and this returns why the first time only.
    pub fn run(
        &mut self,
        should_panic: &ShouldPanic,
        trace_context: Option<(u64, u64)>,
        trace_agent_url: Option<&str>,
    ) -> Result<AttemptExecution, Option<&SpawnFallback>> {
        if self.fallback.is_some() {
            return Err(None);
        }
        let attempt = match &*self.runner {
            Ok(runner) => runner.run(&self.task, self.nocapture, should_panic, trace_context, trace_agent_url),
            Err(reason) => Err(reason.clone()),
        };
        match attempt {
            Ok(executed) => Ok(executed),
            Err(reason) => {
                self.fallback = Some(reason);
                Err(self.fallback.as_ref())
            }
        }
    }
}

/// Runs one execution of a test in a new process of the same test binary.
#[derive(Clone)]
pub struct RetryRunner {
    exe: PathBuf,
    working_dir: PathBuf,
    temp_dir: PathBuf,
    env: Vec<(OsString, OsString)>,
}

impl RetryRunner {
    /// Runs in the test process before any test does, so that a test that changes the working
    /// directory or the environment cannot change what a retry sees.
    pub fn new() -> Result<RetryRunner, SpawnFallback> {
        let exe = std::env::current_exe().map_err(|error| SpawnFallback::NoExecutable(error.to_string()))?;
        let working_dir =
            std::env::current_dir().map_err(|error| SpawnFallback::NoWorkingDirectory(error.to_string()))?;
        let temp_dir = temp_dir(&working_dir);
        Ok(RetryRunner {
            exe,
            working_dir,
            temp_dir,
            env: std::env::vars_os().collect(),
        })
    }

    /// Runs `task` and returns what the body did, or why the new process could not run it.
    pub fn run(
        &self,
        task: &WorkerTask,
        nocapture: bool,
        should_panic: &ShouldPanic,
        trace_context: Option<(u64, u64)>,
        trace_agent_url: Option<&str>,
    ) -> Result<AttemptExecution, SpawnFallback> {
        let result = TempFile::create(&self.temp_dir, "result").map_err(SpawnFallback::TempFile)?;
        let capture = match nocapture {
            true => None,
            false => Some(TempFile::create(&self.temp_dir, "output").map_err(SpawnFallback::TempFile)?),
        };
        let mut command = Command::new(&self.exe);
        command
            .args(std::env::args_os().skip(1))
            .env_clear()
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .env(ENV_TEST, &task.test)
            .env(ENV_OCCURRENCE, task.occurrence.to_string())
            .env(ENV_RESULT, result.path())
            .current_dir(&self.working_dir)
            .stdin(Stdio::null());
        if let Some((trace_id, span_id)) = trace_context {
            command
                .env(ENV_TRACE_ID, trace_id.to_string())
                .env(ENV_SPAN_ID, span_id.to_string());
        }
        if let Some(url) = trace_agent_url {
            if let Some((_, existing)) = self.env.iter().find(|(k, _)| k == "DD_TRACE_AGENT_URL") {
                if existing != url {
                    debug!(
                        "overriding inherited DD_TRACE_AGENT_URL ({}) with local sidecar receiver ({url}) in retry worker",
                        existing.to_string_lossy()
                    );
                }
            }
            command.env(ENV_TRACE_AGENT_URL, url).env("DD_TRACE_AGENT_URL", url);
        }
        match &capture {
            Some(capture) => {
                let stdout = capture.handle().map_err(SpawnFallback::TempFile)?;
                let stderr = capture.handle().map_err(SpawnFallback::TempFile)?;
                command.stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
            }
            None => {
                command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
            }
        }
        let start = now_nanos();
        let clock = Instant::now();
        let mut child = command
            .spawn()
            .map_err(|error| SpawnFallback::Spawn(format!("{}: {error}", self.exe.display())))?;
        let waited = child.wait();
        let duration = clock.elapsed();
        if let Some(capture) = &capture {
            capture.replay();
        }
        let report = read_report(result.path()).and_then(|input| WorkerReport::decode(&input));
        match report {
            Ok(WorkerReport::Completed {
                executed,
                expected_matched,
            }) => Ok(reported(executed, expected_matched, &waited, should_panic)),
            Ok(WorkerReport::TestNotFound { test, occurrence }) => {
                Err(SpawnFallback::TestNotFound { test, occurrence })
            }
            Ok(WorkerReport::NotStarted(reason)) => Err(SpawnFallback::NotStarted(reason)),
            Err(error) => {
                debug!("a retry process reported no result: {error}");
                Ok(AttemptExecution {
                    start,
                    duration,
                    outcome: BodyOutcome::Exited(waited_exit(&waited, false)),
                })
            }
        }
    }
}

/// Reads at most `CAPTURE_LIMIT` bytes of the file a retry process reports to.
fn read_report(path: &Path) -> Result<String, String> {
    let shown = path.display();
    let file = File::open(path).map_err(|error| format!("opening {shown}: {error}"))?;
    let mut bytes = Vec::new();
    file.take(CAPTURE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("reading {shown}: {error}"))?;
    if bytes.len() as u64 > CAPTURE_LIMIT {
        return Err(format!("{shown} holds more than {CAPTURE_LIMIT} bytes"));
    }
    String::from_utf8(bytes).map_err(|error| format!("reading {shown}: {error}"))
}

/// The outcome of a retry that reported `executed` and then ended with `waited`.
///
/// A process that ends with an error after reporting an execution that passes for the test
/// contradicts its own report, so the execution fails. What it reported about a failing
/// execution stands on its own.
fn reported(
    mut executed: AttemptExecution,
    expected_matched: bool,
    waited: &Result<ExitStatus, std::io::Error>,
    should_panic: &ShouldPanic,
) -> AttemptExecution {
    if let (true, ShouldPanic::YesWithMessage(expected)) = (expected_matched, should_panic) {
        keep_expected(&mut executed.outcome, expected);
    }
    let passed = classify(should_panic, &executed.outcome).is_none();
    if passed && !matches!(waited, Ok(status) if status.success()) {
        executed.outcome = BodyOutcome::Exited(waited_exit(waited, true));
    }
    executed
}

/// Puts back the expected text a bounded message lost, so the body earns the verdict it ran for.
fn keep_expected(outcome: &mut BodyOutcome, expected: &str) {
    match outcome {
        BodyOutcome::Panicked(panic) if !panic.opaque && !panic.message.contains(expected) => {
            panic.message = expected.to_string();
        }
        BodyOutcome::ReturnedError(message) if !message.contains(expected) => *message = expected.to_string(),
        _ => {}
    }
}

fn waited_exit(waited: &Result<ExitStatus, std::io::Error>, reported: bool) -> ProcessExit {
    match waited {
        Ok(status) => process_exit(status, reported),
        Err(error) => ProcessExit {
            kind: "exit",
            message: format!("the retry process could not be reaped: {error}"),
        },
    }
}

fn process_exit(status: &ExitStatus, reported: bool) -> ProcessExit {
    let when = match reported {
        true => "after the test finished",
        false => "before it reported the test's result",
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return ProcessExit {
                kind: "signal",
                message: format!("the retry process was terminated by signal {signal} {when}"),
            };
        }
    }
    match status.code() {
        Some(code) => ProcessExit {
            kind: "exit",
            message: format!("the retry process exited with code {code} {when}"),
        },
        None => ProcessExit {
            kind: "exit",
            message: format!("the retry process ended {when}"),
        },
    }
}

/// A file this process owns alone, removed when it goes away.
struct TempFile {
    path: PathBuf,
    file: File,
}

/// Most bytes of retry output that a replay prints, so one test cannot flood the run.
const CAPTURE_LIMIT: u64 = 16 << 20;

impl TempFile {
    fn create(dir: &Path, tag: &str) -> Result<TempFile, String> {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        for _ in 0..16 {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.subsec_nanos())
                .unwrap_or(0);
            let path = dir.join(format!(
                "dd-test-{tag}-{}-{nonce}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let mut options = OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = match options.open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("creating {}: {error}", path.display())),
            };
            // The umask masks away the mode `create` asks for, and the worker must be able to
            // open the result file whatever umask this process runs under.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Err(error) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
                    return Err(format!("setting the mode of {}: {error}", path.display()));
                }
            }
            return Ok(TempFile { path, file });
        }
        Err(format!("creating a temporary file in {}", dir.display()))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn handle(&self) -> Result<File, String> {
        self.file
            .try_clone()
            .map_err(|error| format!("cloning {}: {error}", self.path.display()))
    }

    /// Prints what the retry process wrote, up to `CAPTURE_LIMIT` bytes.
    fn replay(&self) {
        match self.captured() {
            Ok((bytes, truncated)) => {
                print!("{}", String::from_utf8_lossy(&bytes));
                if truncated {
                    println!(
                        "[the retry process wrote more than {} MiB of output, the rest is not shown]",
                        CAPTURE_LIMIT >> 20
                    );
                }
            }
            Err(error) => debug!("could not read the output of a retry process: {error}"),
        }
    }

    /// What the retry process wrote, up to `CAPTURE_LIMIT` bytes, and whether it wrote more.
    ///
    /// A fresh handle keeps the cursor of this one, and of any process that still writes, apart.
    fn captured(&self) -> Result<(Vec<u8>, bool), String> {
        let path = self.path.display();
        let file = File::open(&self.path).map_err(|error| format!("opening {path}: {error}"))?;
        let mut bytes = Vec::new();
        file.take(CAPTURE_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("reading {path}: {error}"))?;
        let truncated = bytes.len() as u64 > CAPTURE_LIMIT;
        bytes.truncate(CAPTURE_LIMIT as usize);
        Ok((bytes, truncated))
    }
}

/// The temporary directory as an absolute path, so a test that changes the working directory
/// before it fails cannot point the retry files somewhere else.
fn temp_dir(working_dir: &Path) -> PathBuf {
    let dir = std::env::temp_dir();
    match dir.is_absolute() {
        true => dir,
        false => working_dir.join(dir),
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{libtest_result, Failure, RawResult};
    use std::sync::Mutex;

    /// The environment is one value per process, so the tests that change it take turns.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// A temporary file where `RetryRunner` puts the files of a retry.
    fn temp_file(tag: &str) -> TempFile {
        TempFile::create(&std::env::temp_dir(), tag).unwrap()
    }

    fn attempt(start: i64, nanos: u64, outcome: BodyOutcome) -> AttemptExecution {
        AttemptExecution {
            start,
            duration: Duration::from_nanos(nanos),
            outcome,
        }
    }

    fn completed(start: i64, nanos: u64, outcome: BodyOutcome) -> WorkerReport {
        WorkerReport::Completed {
            executed: attempt(start, nanos, outcome),
            expected_matched: false,
        }
    }

    /// The report of a body the harness ran, with the details a report has room for.
    fn bounded(outcome: BodyOutcome, should_panic: &ShouldPanic) -> WorkerReport {
        WorkerReport::completed(attempt(1, 2, outcome), should_panic)
    }

    fn panicked(message: &str, opaque: bool) -> BodyOutcome {
        BodyOutcome::Panicked(PanicOutcome {
            message: message.to_string(),
            location: Some("tests/flaky.rs:7:5".to_string()),
            backtrace: Some("stack backtrace:\n   0: flaky".to_string()),
            opaque,
        })
    }

    /// The report after a trip through the file a retry process writes.
    fn round_trip(report: &WorkerReport) -> WorkerReport {
        let file = temp_file("report");
        report.write(file.path()).unwrap();
        let decoded = WorkerReport::decode(&read_report(file.path()).unwrap()).unwrap();
        assert_eq!(&decoded, report, "the report survives the trip through its file");
        decoded
    }

    /// Why the test process fails the execution a report describes, and the text libtest reads.
    fn verdict(report: &WorkerReport, should_panic: &ShouldPanic) -> (Option<Failure>, String) {
        let executed = match report {
            WorkerReport::Completed {
                executed,
                expected_matched,
            } => reported(
                executed.clone(),
                *expected_matched,
                &Ok(ExitStatus::default()),
                should_panic,
            ),
            other => panic!("not the report of an execution: {other:?}"),
        };
        let failure = classify(should_panic, &executed.outcome);
        let result = libtest_result(failure.is_none(), should_panic, &executed.outcome);
        (failure, libtest_text(result))
    }

    /// The text libtest matches `#[should_panic(expected = ...)]` against.
    fn libtest_text(result: RawResult) -> String {
        match result {
            Ok(Err(message)) => message,
            Err(payload) => payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&'static str>().map(|text| text.to_string()))
                .unwrap_or_default(),
            Ok(Ok(())) => String::new(),
        }
    }

    fn expected_matched(report: &WorkerReport) -> bool {
        match report {
            WorkerReport::Completed { expected_matched, .. } => *expected_matched,
            other => panic!("not the report of an execution: {other:?}"),
        }
    }

    /// The message a report holds.
    fn message_of(report: &WorkerReport) -> String {
        match report {
            WorkerReport::Completed { executed, .. } => match &executed.outcome {
                BodyOutcome::ReturnedError(message) => message.clone(),
                BodyOutcome::Panicked(panic) => panic.message.clone(),
                other => panic!("not a report of a message: {other:?}"),
            },
            other => panic!("not the report of an execution: {other:?}"),
        }
    }

    #[test]
    fn reports_round_trip_through_json() {
        let reports = [
            completed(1_700_000_000_123_456_789, 4_500, BodyOutcome::Ok),
            completed(1, 2, BodyOutcome::ReturnedError("2 is not 3".to_string())),
            completed(1, 2, panicked("boom", false)),
            completed(1, 2, panicked("Box<dyn Any>", true)),
            WorkerReport::Completed {
                executed: attempt(1, 2, BodyOutcome::ReturnedError("boom".to_string())),
                expected_matched: true,
            },
            completed(
                1,
                2,
                BodyOutcome::Exited(ProcessExit {
                    kind: "signal",
                    message: "the retry process was terminated by signal 6 before it reported the test's result".into(),
                }),
            ),
            WorkerReport::TestNotFound {
                test: "tests::flaky".to_string(),
                occurrence: 2,
            },
            WorkerReport::NotStarted("the test function needs the first process".to_string()),
        ];
        for report in &reports {
            let encoded = report.encode();
            assert_eq!(WorkerReport::decode(&encoded).as_ref(), Ok(report), "{encoded}");
        }
    }

    #[test]
    fn keeps_every_digit_of_64_bit_timings() {
        let report = completed(i64::MAX, u64::MAX, BodyOutcome::Ok);
        let encoded = report.encode();
        assert!(
            encoded.contains(&format!("\"start\":\"{}\"", i64::MAX)),
            "the start is a decimal string, which JSON numbers cannot hold: {encoded}"
        );
        assert!(
            encoded.contains(&format!("\"duration_nanos\":\"{}\"", u64::MAX)),
            "{encoded}"
        );
        assert_eq!(WorkerReport::decode(&encoded).as_ref(), Ok(&report));
    }

    #[test]
    fn keeps_messages_that_hold_escapes() {
        let message = "left: \"2\"\\ right:\n\ttab\r\u{0}\u{1} é 😀";
        let report = completed(1, 2, BodyOutcome::ReturnedError(message.to_string()));
        assert_eq!(WorkerReport::decode(&report.encode()).as_ref(), Ok(&report));
    }

    #[test]
    fn rejects_reports_that_are_not_exactly_right() {
        let ok = completed(10, 20, BodyOutcome::Ok).encode();
        assert!(WorkerReport::decode(&ok).is_ok());
        let cases = [
            (String::new(), "an empty file"),
            ("{".to_string(), "truncated JSON"),
            ("[]".to_string(), "not an object"),
            (ok.replace("\"completed\"", "\"unknown\""), "unknown kind"),
            (ok.replace("\"ok\"", "\"unknown\""), "unknown outcome"),
            (ok.replace("\"10\"", "10"), "a start that is not a string"),
            (ok.replace("\"20\"", "\"twenty\""), "a duration that is not a number"),
            (ok.replace("\"20\"", "\"-20\""), "a negative duration"),
            (ok.replace("\"10\"", "\"1.5\""), "a fractional start"),
            (
                ok.replace("{\"duration_nanos\"", "{\"extra\":1,\"duration_nanos\""),
                "an unknown field",
            ),
        ];
        for (input, what) in cases {
            assert!(WorkerReport::decode(&input).is_err(), "{what}: {input}");
        }

        let panics = completed(1, 2, panicked("boom", false)).encode();
        for input in [
            panics.replace("\"opaque\":false", "\"opaque\":\"false\""),
            panics.replace("\"opaque\":false,", ""),
            panics.replace("\"location\":\"tests/flaky.rs:7:5\"", "\"location\":7"),
            panics.replace("\"backtrace\":", "\"backtrace\":7,\"other\":"),
        ] {
            assert!(WorkerReport::decode(&input).is_err(), "{input}");
        }

        let missing = completed(1, 2, BodyOutcome::Ok).encode();
        assert!(WorkerReport::decode(&missing.replace(",\"kind\":\"completed\"", "")).is_err());
        assert!(WorkerReport::decode(&missing.replace("\"kind\":\"completed\",", "")).is_err());

        let exited = completed(
            1,
            2,
            BodyOutcome::Exited(ProcessExit {
                kind: "signal",
                message: "ended".into(),
            }),
        )
        .encode();
        assert!(WorkerReport::decode(&exited.replace("\"signal\"", "\"abort\"")).is_err());

        let expected = WorkerReport::Completed {
            executed: attempt(1, 2, BodyOutcome::ReturnedError("boom".to_string())),
            expected_matched: true,
        }
        .encode();
        assert!(WorkerReport::decode(&expected).is_ok());
        for input in [
            expected.replace("\"expected_matched\":true", "\"expected_matched\":\"true\""),
            expected.replace("\"expected_matched\":true", "\"expected_matched\":null"),
            expected.replace("\"expected_matched\":true", "\"expected_matched\":1"),
        ] {
            assert!(WorkerReport::decode(&input).is_err(), "{input}");
        }
        for report in [
            completed(1, 2, panicked("boom", false)),
            completed(1, 2, BodyOutcome::ReturnedError("boom".to_string())),
        ] {
            let input = report
                .encode()
                .replace("\"message\"", "\"expected_matched\":false,\"message\"");
            assert_eq!(
                WorkerReport::decode(&input).as_ref(),
                Ok(&report),
                "a report that says the details kept the expected text decodes to itself: {input}"
            );
        }
        for outcome in [
            completed(1, 2, BodyOutcome::Ok).encode(),
            completed(
                1,
                2,
                BodyOutcome::Exited(ProcessExit {
                    kind: "exit",
                    message: "ended".into(),
                }),
            )
            .encode(),
        ] {
            let input = outcome.replace("\"duration_nanos\"", "\"expected_matched\":true,\"duration_nanos\"");
            assert!(WorkerReport::decode(&input).is_err(), "{input}");
        }
    }

    #[test]
    fn writes_a_report_to_a_file_and_reads_it_back() {
        let file = temp_file("report");
        let report = completed(7, 8, BodyOutcome::Ok);
        report.write(file.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(file.path()).unwrap(),
            report.encode(),
            "the file holds exactly the report"
        );
        assert_eq!(
            WorkerReport::decode(&std::fs::read_to_string(file.path()).unwrap()),
            Ok(report)
        );
    }

    #[test]
    fn creates_empty_files_only_this_process_can_read() {
        let first = temp_file("worker");
        let second = temp_file("worker");
        assert_ne!(first.path(), second.path());
        assert_eq!(std::fs::read(first.path()).unwrap(), b"", "the file starts empty");
        assert!(second.path().is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(first.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "only this user can read it");
        }
        let path = first.path().to_path_buf();
        drop(first);
        assert!(!path.exists(), "the file is removed when it goes away");
    }

    #[test]
    fn appends_to_the_capture_file_and_reads_it_from_the_start() {
        let file = temp_file("output");
        let mut handle = file.handle().unwrap();
        handle.write_all(b"first").unwrap();
        handle.write_all(b" second").unwrap();
        drop(handle);
        assert_eq!(file.captured().unwrap(), (b"first second".to_vec(), false));
        assert_eq!(
            file.captured().unwrap(),
            (b"first second".to_vec(), false),
            "reading starts over"
        );
    }

    #[test]
    fn stops_reading_a_capture_at_the_limit() {
        let file = temp_file("output");
        file.handle().unwrap().set_len(CAPTURE_LIMIT + 1).unwrap();
        let (bytes, truncated) = file.captured().unwrap();
        assert_eq!(bytes.len() as u64, CAPTURE_LIMIT);
        assert!(truncated, "the file holds more than the replay shows");

        let empty = temp_file("output");
        assert_eq!(empty.captured().unwrap(), (Vec::new(), false));
    }

    #[test]
    fn reads_a_report_only_up_to_the_limit() {
        let file = temp_file("report");
        assert_eq!(read_report(file.path()).unwrap(), "", "an empty report is no report");
        file.handle().unwrap().write_all(b"{}").unwrap();
        assert_eq!(read_report(file.path()).unwrap(), "{}");
        file.handle().unwrap().set_len(CAPTURE_LIMIT + 1).unwrap();
        assert!(
            read_report(file.path()).is_err(),
            "a report larger than the limit is not read into memory"
        );
    }

    #[test]
    fn takes_the_worker_job_from_the_environment_once() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        const KEPT: &str = "DD_TEST_INTERNAL_RETRY_UNRELATED";
        assert_eq!(take_from_env(), None, "an ordinary run is not a worker");
        std::env::set_var(ENV_TEST, "tests::flaky");
        std::env::set_var(ENV_OCCURRENCE, "1");
        std::env::set_var(ENV_RESULT, "/tmp/dd-test-report.json");
        std::env::set_var(KEPT, "kept");
        let job = take_from_env()
            .expect("the variables describe a worker")
            .expect("the job is complete");
        assert_eq!(job.task.test, "tests::flaky");
        assert_eq!(job.task.occurrence, 1);
        assert_eq!(job.result, PathBuf::from("/tmp/dd-test-report.json"));
        assert_eq!(std::env::var(KEPT).unwrap(), "kept", "other variables stay");
        for key in ENV_VARS {
            assert!(std::env::var_os(key).is_none(), "{key} is removed");
        }
        assert_eq!(take_from_env(), None, "a worker strips the variables once");
        std::env::remove_var(KEPT);
    }

    #[test]
    fn rejects_a_worker_job_that_is_not_complete() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cases = [
            (Some("tests::flaky"), None, Some("/tmp/report.json")),
            (None, Some("1"), Some("/tmp/report.json")),
            (Some("tests::flaky"), Some("1"), None),
            (Some("tests::flaky"), Some("first"), Some("/tmp/report.json")),
            (Some("tests::flaky"), Some("-1"), Some("/tmp/report.json")),
            (Some(""), Some("1"), Some("/tmp/report.json")),
            (Some("tests::flaky"), Some("1"), Some("")),
        ];
        for (test, occurrence, result) in cases {
            for (key, value) in [(ENV_TEST, test), (ENV_OCCURRENCE, occurrence), (ENV_RESULT, result)] {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
            let error = take_from_env()
                .expect("the variables describe a worker")
                .expect_err("the job is not complete");
            assert!(!error.is_empty(), "{test:?} {occurrence:?} {result:?}");
            for key in ENV_VARS {
                assert!(std::env::var_os(key).is_none(), "{key} is removed");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn explains_why_a_retry_process_ended() {
        use std::os::unix::process::ExitStatusExt;

        let exited = process_exit(&ExitStatus::from_raw(0), false);
        assert_eq!(exited.kind, "exit");
        assert_eq!(
            exited.message,
            "the retry process exited with code 0 before it reported the test's result"
        );

        let failed = process_exit(&ExitStatus::from_raw(2 << 8), false);
        assert_eq!(failed.kind, "exit");
        assert!(failed.message.contains("code 2"), "{}", failed.message);

        let killed = process_exit(&ExitStatus::from_raw(11), false);
        assert_eq!(killed.kind, "signal");
        assert!(killed.message.contains("signal 11"), "{}", killed.message);

        let afterwards = process_exit(&ExitStatus::from_raw(3 << 8), true);
        assert_eq!(
            afterwards.message,
            "the retry process exited with code 3 after the test finished"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_ends_after_the_report_fails_only_a_passed_execution() {
        use std::os::unix::process::ExitStatusExt;

        let failed: Result<ExitStatus, std::io::Error> = Ok(ExitStatus::from_raw(3 << 8));
        let passed = AttemptExecution {
            start: 1,
            duration: Duration::from_millis(1),
            outcome: BodyOutcome::Ok,
        };
        let ended = BodyOutcome::Exited(ProcessExit {
            kind: "exit",
            message: "the retry process exited with code 3 after the test finished".into(),
        });
        assert_eq!(
            reported(passed.clone(), false, &failed, &ShouldPanic::No).outcome,
            ended,
            "an exit after a pass contradicts the report"
        );
        assert_eq!(
            reported(passed.clone(), false, &Ok(ExitStatus::from_raw(0)), &ShouldPanic::No).outcome,
            BodyOutcome::Ok,
            "a process that ends cleanly keeps the pass it reported"
        );

        let reported_panic = panicked("boom", false);
        let failing = AttemptExecution {
            outcome: reported_panic.clone(),
            ..passed
        };
        assert_eq!(
            reported(failing.clone(), false, &failed, &ShouldPanic::No).outcome,
            reported_panic,
            "what the test reported about a panic stands on its own"
        );
        assert_eq!(
            reported(
                failing.clone(),
                false,
                &failed,
                &ShouldPanic::YesWithMessage("boom".into())
            )
            .outcome,
            ended,
            "a panic the test expects passes it, so its exit contradicts the report"
        );
        assert_eq!(
            reported(failing, false, &failed, &ShouldPanic::YesWithMessage("other".into())).outcome,
            reported_panic,
            "a panic the test did not expect keeps the details it reported"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_ends_after_a_rebuilt_match_fails_the_execution() {
        use std::os::unix::process::ExitStatusExt;

        let expected = "e".repeat(MAX_REPORT_MESSAGE + 1);
        let should_panic = ShouldPanic::YesWithMessage(expected.clone());
        let report = round_trip(&bounded(
            panicked(&format!("before {expected} after"), false),
            &should_panic,
        ));
        assert!(
            expected_matched(&report),
            "the expected text is longer than a report holds, so the details dropped it"
        );
        let (failure, _) = verdict(&report, &should_panic);
        assert_eq!(failure, None, "the text the report puts back passes the test");

        let executed = match &report {
            WorkerReport::Completed { executed, .. } => executed.clone(),
            other => panic!("not the report of an execution: {other:?}"),
        };
        let failed: Result<ExitStatus, std::io::Error> = Ok(ExitStatus::from_raw(3 << 8));
        assert_eq!(
            reported(executed, true, &failed, &should_panic).outcome,
            BodyOutcome::Exited(ProcessExit {
                kind: "exit",
                message: "the retry process exited with code 3 after the test finished".into(),
            }),
            "the pass the report puts back contradicts the exit that follows it"
        );
    }

    #[test]
    fn bounds_a_panic_the_test_expects() {
        let message = "x".repeat(CAPTURE_LIMIT as usize + 1);
        let should_panic = ShouldPanic::Yes;
        let report = bounded(panicked(&message, false), &should_panic);
        assert!(report.encode().len() as u64 <= CAPTURE_LIMIT);
        assert_eq!(verdict(&round_trip(&report), &should_panic).0, None);
    }

    #[test]
    fn keeps_the_expected_text_of_a_panic_past_the_report_limit() {
        let message = format!("{}needle", "x".repeat(CAPTURE_LIMIT as usize + 1));
        let should_panic = ShouldPanic::YesWithMessage("needle".to_string());
        let report = bounded(panicked(&message, false), &should_panic);
        assert!(
            message_of(&report).ends_with("needle"),
            "the window holds the expected text"
        );
        assert!(report.encode().len() as u64 <= CAPTURE_LIMIT);

        let (failure, shown) = verdict(&round_trip(&report), &should_panic);
        assert_eq!(failure, None, "the panic the test expects passes it");
        assert!(shown.contains("needle"), "libtest reads the expected text: {shown:?}");
        assert!(shown.len() <= MAX_REPORT_MESSAGE);
    }

    #[test]
    fn keeps_the_details_around_expected_text_that_fits_in_a_report() {
        let oversized = format!("needle{}", "x".repeat(MAX_REPORT_MESSAGE));
        let should_panic = ShouldPanic::YesWithMessage("needle".to_string());
        let report = bounded(panicked(&oversized, false), &should_panic);
        assert!(
            !expected_matched(&report),
            "the window holds the expected text on its own"
        );
        assert_eq!(
            message_of(&report).len(),
            MAX_REPORT_MESSAGE,
            "the window keeps the details after the expected text"
        );
        assert!(message_of(&report).starts_with("needle"));
        assert!(report.encode().len() as u64 <= CAPTURE_LIMIT);

        let empty = ShouldPanic::YesWithMessage(String::new());
        let report = bounded(panicked(&oversized, false), &empty);
        assert!(!expected_matched(&report));
        assert_eq!(message_of(&report), oversized[..MAX_REPORT_MESSAGE].to_string());
        let (failure, _) = verdict(&round_trip(&report), &empty);
        assert_eq!(failure, None, "every message holds the text the test expects");

        let exact = "x".repeat(MAX_REPORT_MESSAGE);
        let report = bounded(panicked(&exact, false), &should_panic);
        assert_eq!(message_of(&report), exact, "a message that fits is reported whole");
        assert!(!expected_matched(&report));
        assert!(report.encode().len() as u64 <= CAPTURE_LIMIT);
    }

    #[test]
    fn reports_a_wrong_message_for_a_panic_past_the_report_limit() {
        let should_panic = ShouldPanic::YesWithMessage("needle".to_string());
        let report = bounded(panicked(&"x".repeat(CAPTURE_LIMIT as usize + 1), false), &should_panic);
        assert!(!expected_matched(&report));
        assert!(report.encode().len() as u64 <= CAPTURE_LIMIT);
        let (failure, _) = verdict(&round_trip(&report), &should_panic);
        assert!(matches!(failure, Some(Failure::WrongPanicMessage(_))), "{failure:?}");

        // The expected text is short, and its letters sit at both ends of the message.
        let split = ShouldPanic::YesWithMessage("ab".to_string());
        let message = format!("a{}b", "x".repeat(CAPTURE_LIMIT as usize + (1 << 20)));
        let report = bounded(panicked(&message, false), &split);
        assert!(!expected_matched(&report));
        assert!(report.encode().len() as u64 <= CAPTURE_LIMIT);
        let (failure, _) = verdict(&round_trip(&report), &split);
        assert!(matches!(failure, Some(Failure::WrongPanicMessage(_))), "{failure:?}");
    }

    #[test]
    fn bounds_a_returned_error_the_test_expects() {
        let should_panic = ShouldPanic::YesWithMessage("needle".to_string());
        for matched in [true, false] {
            let message = match matched {
                true => format!("{}needle", "e".repeat(CAPTURE_LIMIT as usize + 1)),
                false => "e".repeat(CAPTURE_LIMIT as usize + 1),
            };
            let report = bounded(BodyOutcome::ReturnedError(message), &should_panic);
            assert!(
                !expected_matched(&report),
                "a window holds the expected text on its own"
            );
            assert!(report.encode().len() as u64 <= CAPTURE_LIMIT);
            let (failure, shown) = verdict(&round_trip(&report), &should_panic);
            match matched {
                true => {
                    assert_eq!(failure, None);
                    assert!(shown.contains("needle"), "{shown:?}");
                }
                false => assert!(matches!(failure, Some(Failure::WrongPanicMessage(_))), "{failure:?}"),
            }
        }
    }

    #[test]
    fn keeps_the_verdict_of_expected_text_longer_than_the_report_limit() {
        let expected = "e".repeat(MAX_REPORT_MESSAGE + 1);
        let should_panic = ShouldPanic::YesWithMessage(expected.clone());

        let matching = bounded(panicked(&format!("before {expected} after"), false), &should_panic);
        assert!(expected_matched(&matching));
        let (failure, shown) = verdict(&round_trip(&matching), &should_panic);
        assert_eq!(failure, None, "the report puts back the text its details dropped");
        assert_eq!(shown, expected, "libtest reads the text the body panicked with");

        let other = bounded(panicked(&"x".repeat(2 * MAX_REPORT_MESSAGE), false), &should_panic);
        assert!(!expected_matched(&other));
        let (failure, _) = verdict(&round_trip(&other), &should_panic);
        assert!(matches!(failure, Some(Failure::WrongPanicMessage(_))), "{failure:?}");

        let error = bounded(
            BodyOutcome::ReturnedError(format!("before {expected} after")),
            &should_panic,
        );
        assert!(expected_matched(&error));
        let (failure, shown) = verdict(&round_trip(&error), &should_panic);
        assert_eq!(failure, None);
        assert_eq!(shown, expected);
    }

    #[test]
    fn cuts_every_detail_on_a_character_boundary() {
        let filler = "x".repeat(MAX_REPORT_MESSAGE - 1);
        let message = format!("{filler}é{}", "y".repeat(64));
        let report = bounded(panicked(&message, false), &ShouldPanic::Yes);
        let kept = match &report {
            WorkerReport::Completed {
                executed:
                    AttemptExecution {
                        outcome: BodyOutcome::Panicked(panic),
                        ..
                    },
                ..
            } => panic.message.clone(),
            other => panic!("not the report of a panic: {other:?}"),
        };
        assert_eq!(kept, filler, "the cut drops the whole character it lands in");
        assert!(report.encode().len() as u64 <= CAPTURE_LIMIT);
        round_trip(&report);

        // The window starts one byte into a two-byte character, so it moves forward to the next.
        let needle = "late-needle";
        let should_panic = ShouldPanic::YesWithMessage(needle.to_string());
        let message = format!("a{}{needle}", "é".repeat(524_298));
        let report = bounded(panicked(&message, false), &should_panic);
        let (failure, shown) = verdict(&round_trip(&report), &should_panic);
        assert_eq!(failure, None);
        assert!(
            shown.starts_with('é'),
            "the window starts on a character boundary: {shown:?}"
        );
        assert!(shown.contains(needle));
        assert!(
            shown.len() < MAX_REPORT_MESSAGE,
            "the window gives up a byte to the cut"
        );
    }

    #[test]
    fn bounds_the_encoded_size_of_a_report() {
        let control = "\u{1}".repeat(CAPTURE_LIMIT as usize + 1);
        let report = bounded(
            BodyOutcome::Panicked(PanicOutcome {
                message: control.clone(),
                location: Some(control.clone()),
                backtrace: Some(control.clone()),
                opaque: false,
            }),
            &ShouldPanic::No,
        );
        assert!(
            report.encode().len() as u64 <= CAPTURE_LIMIT,
            "the six bytes one control byte escapes to stay under the limit a report is read at"
        );
        round_trip(&report);
    }

    #[test]
    fn bounds_a_report_that_skips_the_constructor() {
        let long = "x".repeat(CAPTURE_LIMIT as usize + 1);
        let reports = [
            WorkerReport::Completed {
                executed: attempt(1, 2, BodyOutcome::ReturnedError(long.clone())),
                expected_matched: false,
            },
            WorkerReport::Completed {
                executed: attempt(1, 2, panicked(&long, true)),
                expected_matched: false,
            },
            WorkerReport::Completed {
                executed: attempt(
                    1,
                    2,
                    BodyOutcome::Exited(ProcessExit {
                        kind: "exit",
                        message: long.clone(),
                    }),
                ),
                expected_matched: false,
            },
            WorkerReport::TestNotFound {
                test: long.clone(),
                occurrence: 0,
            },
            WorkerReport::NotStarted(long.clone()),
        ];
        for report in &reports {
            let encoded = report.encode();
            assert!(encoded.len() as u64 <= CAPTURE_LIMIT, "{} bytes", encoded.len());
            assert!(WorkerReport::decode(&encoded).is_ok(), "{} bytes", encoded.len());
        }
    }

    #[test]
    fn a_runner_that_cannot_start_is_asked_once() {
        let runner = Arc::new(Err(SpawnFallback::NoExecutable("no path".into())));
        let task = WorkerTask {
            test: "tests::flaky".into(),
            occurrence: 0,
        };
        let mut retries = Retries::new(runner, task, false);
        let first = retries
            .run(&ShouldPanic::No, None, None)
            .expect_err("the runner holds no path");
        assert_eq!(
            first.map(ToString::to_string),
            Some("the path of the test binary is unknown: no path".to_string())
        );
        assert_eq!(
            retries
                .run(&ShouldPanic::No, None, None)
                .expect_err("the retries fell back")
                .map(ToString::to_string),
            None,
            "the reason is reported once"
        );
    }

    #[test]
    fn explains_every_fallback() {
        let cases = [
            SpawnFallback::NoExecutable("no path".into()),
            SpawnFallback::NoWorkingDirectory("no directory".into()),
            SpawnFallback::TempFile("no room".into()),
            SpawnFallback::Spawn("no fork".into()),
            SpawnFallback::TestNotFound {
                test: "tests::flaky".into(),
                occurrence: 0,
            },
            SpawnFallback::NotStarted("no thread".into()),
        ];
        for case in &cases {
            let message = case.to_string();
            assert!(!message.is_empty());
            assert!(message.chars().all(|c| c != '\n'), "{message}");
        }
    }
}
