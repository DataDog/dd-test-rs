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
const ENV_VARS: [&str; 3] = [ENV_TEST, ENV_OCCURRENCE, ENV_RESULT];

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
    for key in ENV_VARS {
        if std::env::var_os(key).is_some() {
            std::env::remove_var(key);
        }
    }
    Some(read_job(test, occurrence, result))
}

fn read_job(test: Option<String>, occurrence: Option<String>, result: Option<PathBuf>) -> Result<WorkerJob, String> {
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
    })
}

/// What a retry process reports about the execution it ran.
#[derive(Debug, PartialEq, Eq)]
pub enum WorkerReport {
    /// The process ran the test body and reports how it went.
    Completed(AttemptExecution),
    /// The process does not list the test the parent asked for.
    TestNotFound { test: String, occurrence: usize },
    /// The process could not start the test body.
    NotStarted(String),
}

impl WorkerReport {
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
            WorkerReport::Completed(executed) => {
                fields.push(("kind", Value::from("completed")));
                fields.push(("start", Value::from(executed.start.to_string())));
                fields.push(("duration_nanos", Value::from(executed.duration.as_nanos().to_string())));
                match &executed.outcome {
                    BodyOutcome::Ok => fields.push(("outcome", Value::from("ok"))),
                    BodyOutcome::ReturnedError(message) => {
                        fields.push(("outcome", Value::from("returned_error")));
                        fields.push(("message", Value::from(message.clone())));
                    }
                    BodyOutcome::Panicked(panic) => {
                        fields.push(("outcome", Value::from("panicked")));
                        fields.push(("message", Value::from(panic.message.clone())));
                        fields.push(("opaque", Value::from(panic.opaque)));
                        fields.push(("location", optional(panic.location.clone())));
                        fields.push(("backtrace", optional(panic.backtrace.clone())));
                    }
                    BodyOutcome::Exited(exit) => {
                        fields.push(("outcome", Value::from("exited")));
                        fields.push(("exit_kind", Value::from(exit.kind)));
                        fields.push(("message", Value::from(exit.message.clone())));
                    }
                }
            }
            WorkerReport::TestNotFound { test, occurrence } => {
                fields.push(("kind", Value::from("test_not_found")));
                fields.push(("test", Value::from(test.clone())));
                fields.push(("occurrence", Value::from(occurrence.to_string())));
            }
            WorkerReport::NotStarted(reason) => {
                fields.push(("kind", Value::from("not_started")));
                fields.push(("reason", Value::from(reason.clone())));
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
    let outcome = match outcome.as_str() {
        "ok" => {
            only(fields, &["kind", "start", "duration_nanos", "outcome"])?;
            BodyOutcome::Ok
        }
        "returned_error" => {
            only(fields, &["kind", "start", "duration_nanos", "outcome", "message"])?;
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
                ],
            )?;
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
    Ok(WorkerReport::Completed(AttemptExecution {
        start,
        duration: Duration::from_nanos(duration),
        outcome,
    }))
}

fn optional(value: Option<String>) -> Value {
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
    pub fn run(&mut self, should_panic: &ShouldPanic) -> Result<AttemptExecution, Option<&SpawnFallback>> {
        if self.fallback.is_some() {
            return Err(None);
        }
        let attempt = match &*self.runner {
            Ok(runner) => runner.run(&self.task, self.nocapture, should_panic),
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
}

impl RetryRunner {
    /// Runs in the test process before any test does, so that a test that changes the working
    /// directory cannot point the retry files or the new process somewhere else.
    pub fn new() -> Result<RetryRunner, SpawnFallback> {
        let exe = std::env::current_exe().map_err(|error| SpawnFallback::NoExecutable(error.to_string()))?;
        let working_dir =
            std::env::current_dir().map_err(|error| SpawnFallback::NoWorkingDirectory(error.to_string()))?;
        let temp_dir = temp_dir(&working_dir);
        Ok(RetryRunner {
            exe,
            working_dir,
            temp_dir,
        })
    }

    /// Runs `task` and returns what the body did, or why the new process could not run it.
    pub fn run(
        &self,
        task: &WorkerTask,
        nocapture: bool,
        should_panic: &ShouldPanic,
    ) -> Result<AttemptExecution, SpawnFallback> {
        let result = TempFile::create(&self.temp_dir, "result").map_err(SpawnFallback::TempFile)?;
        let capture = match nocapture {
            true => None,
            false => Some(TempFile::create(&self.temp_dir, "output").map_err(SpawnFallback::TempFile)?),
        };
        let mut command = Command::new(&self.exe);
        command
            .args(std::env::args_os().skip(1))
            .env(ENV_TEST, &task.test)
            .env(ENV_OCCURRENCE, task.occurrence.to_string())
            .env(ENV_RESULT, result.path())
            .current_dir(&self.working_dir)
            .stdin(Stdio::null());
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
            Ok(WorkerReport::Completed(executed)) => Ok(reported(executed, &waited, should_panic)),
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
    waited: &Result<ExitStatus, std::io::Error>,
    should_panic: &ShouldPanic,
) -> AttemptExecution {
    let passed = classify(should_panic, &executed.outcome).is_none();
    if passed && !matches!(waited, Ok(status) if status.success()) {
        executed.outcome = BodyOutcome::Exited(waited_exit(waited, true));
    }
    executed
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
    use std::sync::Mutex;

    /// The environment is one value per process, so the tests that change it take turns.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// A temporary file where `RetryRunner` puts the files of a retry.
    fn temp_file(tag: &str) -> TempFile {
        TempFile::create(&std::env::temp_dir(), tag).unwrap()
    }

    fn completed(start: i64, nanos: u64, outcome: BodyOutcome) -> WorkerReport {
        WorkerReport::Completed(AttemptExecution {
            start,
            duration: Duration::from_nanos(nanos),
            outcome,
        })
    }

    fn panicked(message: &str, opaque: bool) -> BodyOutcome {
        BodyOutcome::Panicked(PanicOutcome {
            message: message.to_string(),
            location: Some("tests/flaky.rs:7:5".to_string()),
            backtrace: Some("stack backtrace:\n   0: flaky".to_string()),
            opaque,
        })
    }

    #[test]
    fn reports_round_trip_through_json() {
        let reports = [
            completed(1_700_000_000_123_456_789, 4_500, BodyOutcome::Ok),
            completed(1, 2, BodyOutcome::ReturnedError("2 is not 3".to_string())),
            completed(1, 2, panicked("boom", false)),
            completed(1, 2, panicked("Box<dyn Any>", true)),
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
            reported(passed.clone(), &failed, &ShouldPanic::No).outcome,
            ended,
            "an exit after a pass contradicts the report"
        );
        assert_eq!(
            reported(passed.clone(), &Ok(ExitStatus::from_raw(0)), &ShouldPanic::No).outcome,
            BodyOutcome::Ok,
            "a process that ends cleanly keeps the pass it reported"
        );

        let reported_panic = panicked("boom", false);
        let failing = AttemptExecution {
            outcome: reported_panic.clone(),
            ..passed
        };
        assert_eq!(
            reported(failing.clone(), &failed, &ShouldPanic::No).outcome,
            reported_panic,
            "what the test reported about a panic stands on its own"
        );
        assert_eq!(
            reported(failing.clone(), &failed, &ShouldPanic::YesWithMessage("boom".into())).outcome,
            ended,
            "a panic the test expects passes it, so its exit contradicts the report"
        );
        assert_eq!(
            reported(failing, &failed, &ShouldPanic::YesWithMessage("other".into())).outcome,
            reported_panic,
            "a panic the test did not expect keeps the details it reported"
        );
    }

    #[test]
    fn a_runner_that_cannot_start_is_asked_once() {
        let runner = Arc::new(Err(SpawnFallback::NoExecutable("no path".into())));
        let task = WorkerTask {
            test: "tests::flaky".into(),
            occurrence: 0,
        };
        let mut retries = Retries::new(runner, task, false);
        let first = retries.run(&ShouldPanic::No).expect_err("the runner holds no path");
        assert_eq!(
            first.map(ToString::to_string),
            Some("the path of the test binary is unknown: no path".to_string())
        );
        assert_eq!(
            retries
                .run(&ShouldPanic::No)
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
