// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Drop-in replacement for libtest, injected with `--extern test=` into test builds.
//!
//! The compiler-generated test `main` calls `test::test_main_static`. This crate
//! re-exports the real libtest and overrides that entry point so every test runs
//! through the Datadog engine. Everything else behaves like libtest.

#![feature(test)]
#![allow(unknown_lints, unexpected_cfgs)]

extern crate test as real;

pub use real::*;

use dd_test_core::backend::{locate_agent, AgentClient};
use dd_test_core::context::{self, ContextGuard};
use dd_test_core::engine::{self, Action, AttemptExecution, BodyOutcome, ProcessExit, RawResult, Session, TestInfo};
use dd_test_core::env::flag;
use dd_test_core::ids::now_nanos;
use dd_test_core::panic as panics;
use dd_test_core::protocol::Hello;
use dd_test_core::worker::{self, RetryRunner, WorkerJob, WorkerReport, WorkerTask};
use dd_test_core::{debug, warn};
use std::collections::HashMap;
use std::io::Write;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const RUSTC_VERSION: &str = match option_env!("DD_TEST_RUSTC_VERSION") {
    Some(version) => version,
    None => "unknown",
};
const LIBRARY_VERSION: &str = match option_env!("DD_TEST_LIBRARY_VERSION") {
    Some(version) => version,
    None => "unknown",
};
const AGENT_PATH: Option<&str> = option_env!("DD_TEST_AGENT_PATH");

/// C-ABI lookup for an in-process APM tracer (e.g. `datadog-opentelemetry`) to query the
/// active test's `(trace_id, span_id)` on the current thread. Returns `true` when a test is active
/// and writes both IDs; returns `false` otherwise or on ABI version mismatch.
///
/// # Safety
///
/// `trace_id_out` and `span_id_out` may be null (in which case this function returns `false`
/// without writing). If both are non-null, each must be properly aligned and valid for writes of
/// `u64` for the duration of the call, and must not alias any live reference.
#[no_mangle]
pub unsafe extern "C" fn dd_test_rs_harness_v1_current_context(
    abi_version: u32,
    trace_id_out: *mut u64,
    span_id_out: *mut u64,
) -> bool {
    if abi_version != context::ABI_VERSION || trace_id_out.is_null() || span_id_out.is_null() {
        return false;
    }
    match context::current() {
        Some((trace_id, span_id)) => {
            // SAFETY: caller guarantees non-null pointers are properly aligned and valid for writes.
            unsafe {
                *trace_id_out = trace_id;
                *span_id_out = span_id;
            }
            true
        }
        None => false,
    }
}

/// C-ABI hook for an in-process APM tracer to register a flush callback invoked before the
/// test binary finishes reporting its session (or before a retry worker exits).
///
/// The callback uses `extern "C-unwind"` so panics from Rust `extern "C-unwind" fn()`
/// callbacks are caught and isolated by `context::flush_all()`. It is ABI-compatible with
/// `extern "C" fn()` callers; callers that cannot use `extern "C-unwind"` must not unwind
/// across the C-ABI boundary.
#[no_mangle]
pub extern "C" fn dd_test_rs_harness_v1_register_flush(abi_version: u32, flush_fn: context::FlushCallback) -> bool {
    if abi_version != context::ABI_VERSION {
        return false;
    }
    context::register_flush(flush_fn)
}

/// C-ABI lookup for the local APM trace receiver URL served by `dd-test-agent`.
/// Writes a pointer and byte length to static UTF-8 bytes and returns `true`, or returns `false`
/// if none.
///
/// # Safety
///
/// `ptr_out` and `len_out` may be null (in which case this function returns `false` without
/// writing). If both are non-null, each must be properly aligned and valid for writes (`*const u8`
/// and `usize`, respectively) for the duration of the call, and must not alias any live reference.
#[no_mangle]
pub unsafe extern "C" fn dd_test_rs_harness_v1_trace_agent_url(
    abi_version: u32,
    ptr_out: *mut *const u8,
    len_out: *mut usize,
) -> bool {
    if abi_version != context::ABI_VERSION || ptr_out.is_null() || len_out.is_null() {
        return false;
    }
    match context::trace_agent_url() {
        Some(url) => {
            // SAFETY: `url` has `'static` lifetime inside `OnceLock<String>`, and caller guarantees
            // non-null pointers are properly aligned and valid for writes.
            unsafe {
                *ptr_out = url.as_ptr();
                *len_out = url.len();
            }
            true
        }
        None => false,
    }
}

#[used]
static DD_TEST_ABI_KEEP_CTX: unsafe extern "C" fn(u32, *mut u64, *mut u64) -> bool =
    dd_test_rs_harness_v1_current_context;
#[used]
static DD_TEST_ABI_KEEP_FLUSH: extern "C" fn(u32, context::FlushCallback) -> bool =
    dd_test_rs_harness_v1_register_flush;
#[used]
static DD_TEST_ABI_KEEP_URL: unsafe extern "C" fn(u32, *mut *const u8, *mut usize) -> bool =
    dd_test_rs_harness_v1_trace_agent_url;

fn enabled() -> bool {
    dd_test_core::log::set_debug(flag("DD_TRACE_DEBUG").unwrap_or(false));
    flag("DD_CIVISIBILITY_ENABLED").unwrap_or(true)
}

/// The session finishes after libtest ran every test, instead of in the last test.
const FINISH_AFTER_RUN: bool = cfg!(any(dd_test_exit_callback, dd_test_env_args));

#[cfg(not(dd_test_env_args))]
pub fn test_main_static(tests: &[&TestDescAndFn]) {
    if let Some(job) = worker_job() {
        run_worker(&job, tests);
    }
    if !enabled() {
        return real::test_main_static(tests);
    }
    let args: Vec<String> = std::env::args().collect();
    let mut owned: Vec<TestDescAndFn> = tests.iter().map(|t| make_owned(t)).collect();
    let session = prepare(&args, &mut owned);
    execute(&args, owned, None, session);
}

#[cfg(not(dd_test_env_args))]
pub fn test_main(args: &[String], mut tests: Vec<TestDescAndFn>, options: Option<Options>) {
    if let Some(job) = worker_job() {
        let tests: Vec<&TestDescAndFn> = tests.iter().collect();
        run_worker(&job, &tests);
    }
    if !enabled() {
        return real::test_main(args, tests, options);
    }
    let session = prepare(args, &mut tests);
    execute(args, tests, options, session);
}

#[cfg(dd_test_env_args)]
pub fn test_main_env_args(tests: &[&TestDescAndFn]) -> ExitCode {
    if let Some(job) = worker_job() {
        return run_worker(&job, tests);
    }
    if !enabled() {
        return real::test_main_env_args(tests);
    }
    let args: Vec<String> = std::env::args().collect();
    run_tests(&args, tests)
}

#[cfg(dd_test_env_args)]
pub fn test_main(args: &[String], tests: &[&TestDescAndFn]) -> ExitCode {
    if let Some(job) = worker_job() {
        return run_worker(&job, tests);
    }
    if !enabled() {
        return real::test_main(args, tests);
    }
    run_tests(args, tests)
}

#[cfg(dd_test_env_args)]
fn run_tests(args: &[String], tests: &[&TestDescAndFn]) -> ExitCode {
    let mut owned: Vec<TestDescAndFn> = tests.iter().map(|t| (*t).clone()).collect();
    let Some(session) = prepare(args, &mut owned) else {
        return real::test_main(args, tests);
    };
    let code = real::test_main(args, &owned.iter().collect::<Vec<_>>());
    session.finish();
    code
}

/// The retry job this process was started for, or `None` for an ordinary run.
///
/// A job that cannot be read ends the process: running the whole suite instead would report
/// every test as a first execution to the parent that waits on one of them.
fn worker_job() -> Option<WorkerJob> {
    match worker::take_from_env() {
        None => None,
        Some(Ok(job)) => Some(job),
        Some(Err(error)) => {
            warn!("this process cannot read the retry job it was started for: {error}");
            std::process::exit(1);
        }
    }
}

/// Runs the one test a retry process was started for, and ends the process with the status of
/// its report.
#[cfg(not(dd_test_env_args))]
fn run_worker(job: &WorkerJob, tests: &[&TestDescAndFn]) -> ! {
    std::process::exit(match write_report(job, tests) {
        true => 0,
        false => 1,
    });
}

#[cfg(dd_test_env_args)]
fn run_worker(job: &WorkerJob, tests: &[&TestDescAndFn]) -> ExitCode {
    match write_report(job, tests) {
        true => ExitCode::SUCCESS,
        false => ExitCode::FAILURE,
    }
}

/// Writes the report of the body the parent asked for. Returns whether it was written.
fn write_report(job: &WorkerJob, tests: &[&TestDescAndFn]) -> bool {
    let report = run_task(job, tests);
    let error = report.write(&job.result).err();
    let written = error.is_none();
    finish_worker_io(error);
    written
}

/// Flushes what the body printed, then warns about a report that could not be written, without
/// waiting on a lock a thread the body left behind holds.
///
/// The helper flushes stdout first, because the warning waits on stderr and the output comes
/// first. The report is written by now, or cannot be, so a helper that does not finish in time is
/// left to end with the process.
fn finish_worker_io(report_error: Option<String>) {
    let (finished, is_finished) = std::sync::mpsc::channel();
    let helper = std::thread::Builder::new().spawn(move || {
        let _ = std::io::stdout().flush();
        if let Some(error) = report_error {
            warn!("the retry process could not report its result: {error}");
        }
        let _ = finished.send(());
    });
    if helper.is_ok() {
        let _ = is_finished.recv_timeout(std::time::Duration::from_millis(100));
    }
}

fn run_task(job: &WorkerJob, tests: &[&TestDescAndFn]) -> WorkerReport {
    let Some(test) = retry_test(tests, &job.task) else {
        return WorkerReport::TestNotFound {
            test: job.task.test.clone(),
            occurrence: job.task.occurrence,
        };
    };
    let Some(body) = retry_body(test) else {
        return WorkerReport::NotStarted("the test function cannot run in another process".to_string());
    };
    let should_panic = expected_panic(&test.desc.should_panic);
    panics::install_hook();
    if let Some(url) = &job.trace_agent_url {
        context::set_trace_agent_url(url.clone());
    }
    let trace_context = job.trace_context;
    let name = test.desc.name.as_slice().to_string();
    let thread = std::thread::Builder::new().name(name).spawn(move || {
        panics::clear();
        let _ctx = trace_context.map(|(trace_id, span_id)| ContextGuard::enter(trace_id, span_id));
        let executed = AttemptExecution::in_process(&should_panic, || catch_unwind(AssertUnwindSafe(body)));
        drop(_ctx);
        context::flush_all();
        WorkerReport::completed(executed, &should_panic)
    });
    let handle = match thread {
        Ok(handle) => handle,
        Err(error) => {
            return WorkerReport::NotStarted(format!("the thread that runs the test was not started: {error}"));
        }
    };
    let start = now_nanos();
    let clock = Instant::now();
    match handle.join() {
        Ok(report) => report,
        // The body may have run, so this execution must not run again in the test process.
        Err(_) => WorkerReport::completed(
            AttemptExecution {
                start,
                duration: clock.elapsed(),
                outcome: BodyOutcome::Exited(ProcessExit {
                    kind: "exit",
                    message: "the retry test thread panicked after starting the test".to_string(),
                }),
            },
            &engine::ShouldPanic::No,
        ),
    }
}

/// The test `task` names, numbered the way `occurrences` numbers them.
fn retry_test<'a>(tests: &[&'a TestDescAndFn], task: &WorkerTask) -> Option<&'a TestDescAndFn> {
    let mut named = tests
        .iter()
        .copied()
        .filter(|test| is_test(test) && test.desc.name.as_slice() == task.test);
    named.nth(task.occurrence)
}

#[cfg(not(dd_test_env_args))]
fn retry_body(test: &TestDescAndFn) -> Option<Box<dyn Fn() -> Result<(), String> + Send>> {
    match &test.testfn {
        StaticTestFn(f) => {
            let f = *f;
            Some(Box::new(f))
        }
        _ => None,
    }
}

#[cfg(dd_test_env_args)]
fn retry_body(test: &TestDescAndFn) -> Option<Box<dyn Fn() -> Result<(), String> + Send>> {
    match &test.testfn {
        StaticTestFn(f) => {
            let f = *f;
            Some(Box::new(f))
        }
        DynTestFn(f) => {
            let f = Arc::clone(f);
            Some(Box::new(move || f()))
        }
        _ => None,
    }
}

#[cfg(not(dd_test_env_args))]
fn make_owned(test: &TestDescAndFn) -> TestDescAndFn {
    let testfn = match test.testfn {
        StaticTestFn(f) => StaticTestFn(f),
        StaticBenchFn(f) => StaticBenchFn(f),
        _ => panic!("non-static tests passed to test::test_main_static"),
    };
    TestDescAndFn {
        desc: test.desc.clone(),
        testfn,
    }
}

fn start_session(crate_name: &str, working_dir: &Path) -> Result<Session, String> {
    let agent = locate_agent(AGENT_PATH).ok_or("the dd-test-wrapper agent was not found")?;
    let client = AgentClient::spawn(&agent)?;
    let hello = Hello {
        module: ["DD_TEST_MODULE", "CARGO_PKG_NAME"]
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .find(|m| !m.is_empty())
            .unwrap_or_else(|| crate_name.to_string()),
        crate_name: crate_name.to_string(),
        binary: std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
        rustc_version: RUSTC_VERSION.to_string(),
        library_version: LIBRARY_VERSION.to_string(),
        command: command(),
        working_dir: working_dir.to_string_lossy().to_string(),
        parent_pid: parent_pid(),
    };
    Session::start(&hello, Box::new(client))
}

/// Instruments the tests libtest is about to run. Returns `None`, with the
/// tests unchanged, when they run without Datadog.
fn prepare(args: &[String], tests: &mut [TestDescAndFn]) -> Option<Arc<Session>> {
    let opts = match real::test::parse_opts(args) {
        Some(Ok(opts)) if !opts.list && !opts.bench_benchmarks => opts,
        _ => return None,
    };

    let selected: Vec<usize> = (0..tests.len()).filter(|i| is_selected(&opts, &tests[*i])).collect();
    if selected.is_empty() {
        debug!("no test matches the filters, nothing is reported");
        return None;
    }

    let crate_name = crate_name();
    let working_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // Check that no pre-`main` constructor spawned external threads before `start_session()`
    // spawns our own `dd-test-agent-reader` thread (which only reads the agent stdout pipe,
    // decodes JSON, and sends on an `mpsc` channel, never calling `getenv`). Setting
    // `DD_TRACE_AGENT_URL` here before libtest starts worker threads routes unmodified tracers
    // and child processes to the local CI-intake sidecar; if external threads already existed,
    // we skip `set_var` and rely on the UB-free `dd_test_rs_harness_v1_trace_agent_url` C-ABI hook.
    let no_external_threads_before_session = is_single_threaded_process();
    let session = match start_session(&crate_name, &working_dir) {
        Ok(session) => Arc::new(session),
        Err(error) => {
            warn!("tests are not reported to Datadog: {error}");
            return None;
        }
    };
    if let Some(url) = session.trace_agent_url() {
        context::set_trace_agent_url(url.to_string());
        if no_external_threads_before_session {
            std::env::set_var("DD_TRACE_AGENT_URL", url);
        } else {
            debug!("process already multithreaded before test_main; skipping DD_TRACE_AGENT_URL set_var (using C-ABI URL hook only)");
        }
    }

    let mut source_files = HashMap::new();
    let infos: Vec<TestInfo> = selected
        .iter()
        .map(|i| {
            let desc = &tests[*i].desc;
            let source_file = source_files
                .entry(desc.source_file)
                .or_insert_with(|| source_file(desc.source_file, &working_dir, session.repo_root()))
                .clone();
            test_info(desc, &opts, &crate_name, source_file)
        })
        .collect();
    let plans = session.plan(&infos);
    let retries = time_check_allows_retries(&opts) && session.may_retry(&plans);
    let retry_files = retries.then(|| (occurrences(tests), Arc::new(RetryRunner::new())));

    for ((index, info), plan) in selected.into_iter().zip(infos).zip(plans) {
        match &plan.action {
            Action::Skip { disabled, .. } => {
                session.report_skip(&info, &plan);
                if *disabled {
                    disable(&mut tests[index], &opts);
                }
            }
            Action::Run => {
                let retry = retry_files.as_ref().map(|(occurrences, runner)| {
                    worker::Retries::new(
                        Arc::clone(runner),
                        WorkerTask {
                            test: tests[index].desc.name.as_slice().to_string(),
                            occurrence: occurrences[index],
                        },
                        opts.nocapture,
                    )
                });
                let test = &mut tests[index];
                let original = std::mem::replace(&mut test.testfn, dyn_test_fn(|| Ok(())));
                test.testfn = instrument(original, Arc::clone(&session), info, plan, retries, retry);
            }
        }
    }

    if session.pending() == 0 {
        session.finish();
    }
    Some(session)
}

#[cfg(all(dd_test_exit_callback, not(dd_test_env_args)))]
fn execute(args: &[String], tests: Vec<TestDescAndFn>, options: Option<Options>, session: Option<Arc<Session>>) {
    match session {
        Some(session) => real::test_main_with_exit_callback(args, tests, options, move || session.finish()),
        None => real::test_main(args, tests, options),
    }
}

#[cfg(not(any(dd_test_exit_callback, dd_test_env_args)))]
fn execute(args: &[String], tests: Vec<TestDescAndFn>, options: Option<Options>, _session: Option<Arc<Session>>) {
    real::test_main(args, tests, options);
}

type Call = Box<dyn FnMut() -> Result<(), String> + Send>;

/// The test function, and whether it can run more than once.
#[cfg(not(dd_test_env_args))]
fn callable(testfn: TestFn) -> Result<(bool, Call), TestFn> {
    match testfn {
        StaticTestFn(f) => Ok((true, Box::new(f))),
        DynTestFn(f) => {
            let mut f = Some(f);
            Ok((false, Box::new(move || f.take().map_or(Ok(()), |f| f()))))
        }
        other => Err(other),
    }
}

#[cfg(dd_test_env_args)]
fn callable(testfn: TestFn) -> Result<(bool, Call), TestFn> {
    match testfn {
        StaticTestFn(f) => Ok((true, Box::new(f))),
        DynTestFn(f) => Ok((true, Box::new(move || f()))),
        other => Err(other),
    }
}

#[cfg(not(dd_test_env_args))]
fn dyn_test_fn(f: impl Fn() -> Result<(), String> + Send + Sync + 'static) -> TestFn {
    DynTestFn(Box::new(f))
}

#[cfg(dd_test_env_args)]
fn dyn_test_fn(f: impl Fn() -> Result<(), String> + Send + Sync + 'static) -> TestFn {
    DynTestFn(Arc::new(f))
}

/// libtest times the whole test function, which runs every execution of a test.
fn time_check_allows_retries(opts: &real::test::TestOpts) -> bool {
    match &opts.time_options {
        Some(time) if time.error_on_excess => {
            warn!("--ensure-time is set, so each test runs once, without retries");
            false
        }
        Some(_) => {
            warn!("--report-time reports the total time of all executions of a retried test");
            true
        }
        None => true,
    }
}

fn instrument(
    original: TestFn,
    session: Arc<Session>,
    info: TestInfo,
    plan: engine::TestPlan,
    retries: bool,
    retry: Option<worker::Retries>,
) -> TestFn {
    let (retryable, call) = match callable(original) {
        Ok((retryable, call)) => (retryable && retries, call),
        Err(other) => return other,
    };
    let call = Mutex::new(call);
    let retry = Mutex::new(retry);
    dyn_test_fn(move || {
        let raw: RawResult = session.run(&info, &plan, retryable, &mut |ctx| {
            if ctx.execution == 1 {
                return in_process(&info.should_panic, &call, ctx.trace_id, ctx.span_id);
            }
            let mut retries = retry.lock().unwrap_or_else(|e| e.into_inner());
            let Some(retries) = retries.as_mut() else {
                return in_process(&info.should_panic, &call, ctx.trace_id, ctx.span_id);
            };
            match retries.run(
                &info.should_panic,
                Some((ctx.trace_id, ctx.span_id)),
                session.trace_agent_url(),
            ) {
                Ok(executed) => executed,
                Err(reason) => {
                    if let Some(reason) = reason {
                        warn!("retries of {} run in the test process: {reason}", info.name);
                    }
                    in_process(&info.should_panic, &call, ctx.trace_id, ctx.span_id)
                }
            }
        });
        if session.complete_one() && !FINISH_AFTER_RUN {
            session.finish();
        }
        match raw {
            Ok(result) => result,
            Err(payload) => resume_unwind(payload),
        }
    })
}

fn in_process(should_panic: &engine::ShouldPanic, call: &Mutex<Call>, trace_id: u64, span_id: u64) -> AttemptExecution {
    let mut call = call.lock().unwrap_or_else(|e| e.into_inner());
    let _ctx = ContextGuard::enter(trace_id, span_id);
    AttemptExecution::in_process(should_panic, || catch_unwind(AssertUnwindSafe(&mut *call)))
}

/// Skips a disabled test, including when `--ignored` or `--include-ignored` would run it.
fn disable(test: &mut TestDescAndFn, opts: &real::test::TestOpts) {
    if matches!(opts.run_ignored, RunIgnored::No) {
        test.desc.ignore = true;
        test.desc.ignore_message = Some(engine::DISABLED_SKIP_REASON);
    } else {
        test.desc.should_panic = ShouldPanic::No;
        test.testfn = dyn_test_fn(|| Ok(()));
    }
}

/// Mirrors libtest's filtering so we know which tests this invocation selects.
fn is_selected(opts: &real::test::TestOpts, test: &TestDescAndFn) -> bool {
    if !is_test(test) {
        return false;
    }
    let name = test.desc.name.as_slice();
    let matches = |filter: &String| {
        if opts.filter_exact {
            name == filter.as_str()
        } else {
            name.contains(filter.as_str())
        }
    };
    if !opts.filters.is_empty() && !opts.filters.iter().any(matches) {
        return false;
    }
    if opts.skip.iter().any(matches) {
        return false;
    }
    if opts.exclude_should_panic && !matches!(test.desc.should_panic, ShouldPanic::No) {
        return false;
    }
    !(matches!(opts.run_ignored, RunIgnored::Only) && !test.desc.ignore)
}

/// Whether libtest runs the test function of `test` as a test.
fn is_test(test: &TestDescAndFn) -> bool {
    matches!(test.testfn, StaticTestFn(_) | DynTestFn(_))
}

/// Which test of its name each entry is, counting the tests of the binary in order.
fn occurrences(tests: &[TestDescAndFn]) -> Vec<usize> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    tests
        .iter()
        .map(|test| {
            if !is_test(test) {
                return 0;
            }
            let count = counts.entry(test.desc.name.as_slice()).or_default();
            let occurrence = *count;
            *count += 1;
            occurrence
        })
        .collect()
}

fn test_info(desc: &TestDesc, opts: &real::test::TestOpts, crate_name: &str, source_file: Option<String>) -> TestInfo {
    let (suite, name) = engine::split_test_name(crate_name, desc.name.as_slice());
    TestInfo {
        suite,
        name,
        source_file,
        start_line: desc.start_line as u32,
        end_line: desc.end_line as u32,
        should_panic: expected_panic(&desc.should_panic),
        ignored: desc.ignore && matches!(opts.run_ignored, RunIgnored::No),
        ignore_message: desc.ignore_message.map(str::to_string),
    }
}

fn expected_panic(should_panic: &ShouldPanic) -> engine::ShouldPanic {
    match should_panic {
        ShouldPanic::No => engine::ShouldPanic::No,
        ShouldPanic::Yes => engine::ShouldPanic::Yes,
        ShouldPanic::YesWithMessage(message) => engine::ShouldPanic::YesWithMessage(message.to_string()),
    }
}

/// libtest source paths are relative to the directory Cargo ran rustc in (the
/// workspace root). Resolve them against the package directory's ancestors.
fn source_file(path: &str, working_dir: &Path, repo_root: Option<&Path>) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let path = Path::new(path);
    let absolute = if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        working_dir
            .ancestors()
            .map(|base| base.join(path))
            .find(|candidate| candidate.is_file())
    };
    let relative = absolute
        .as_deref()
        .and_then(|p| p.strip_prefix(repo_root?).ok())
        .unwrap_or(path);
    Some(relative.to_string_lossy().replace('\\', "/"))
}

/// The crate name, from the `<crate>-<metadata hash>` executable name Cargo uses.
fn crate_name() -> String {
    let stem = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_else(|| "tests".to_string());
    match stem.rsplit_once('-') {
        Some((name, hash)) if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => name.to_string(),
        _ => stem,
    }
}

/// The command that started the tests, usually `cargo test ...`, read from the parent process.
fn command() -> String {
    parent_command().unwrap_or_else(|| {
        let mut args = std::env::args();
        let program = args.next().map(|p| file_name(&p)).unwrap_or_default();
        std::iter::once(program).chain(args).collect::<Vec<_>>().join(" ")
    })
}

#[cfg(unix)]
fn parent_command() -> Option<String> {
    dd_test_core::process::cargo_command(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
fn parent_command() -> Option<String> {
    None
}

#[cfg(unix)]
fn parent_pid() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
fn parent_pid() -> Option<u32> {
    None
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

/// Returns `true` when we can verify the current process has only a single thread so
/// `std::env::set_var` cannot race with another thread's `getenv`.
#[cfg(target_os = "linux")]
fn is_single_threaded_process() -> bool {
    std::fs::read_to_string("/proc/self/status").ok().and_then(|status| {
        status
            .lines()
            .find_map(|line| line.strip_prefix("Threads:")?.trim().parse::<usize>().ok())
    }) == Some(1)
}

/// Returns `true` when we can verify the current process has only a single thread on macOS
/// via `proc_pidinfo(getpid(), PROC_PIDTASKINFO, 0, ...)`, checking `pti_threadnum == 1`.
///
/// `ProcTaskInfo` matches Apple XNU's `struct proc_taskinfo` in `<sys/proc_info.h>` (96 bytes
/// on 64-bit Darwin: six `u64` fields at offsets 0..48 followed by twelve `i32` fields at
/// offsets 48..96, with `pti_threadnum` at offset 84).
#[cfg(target_os = "macos")]
fn is_single_threaded_process() -> bool {
    use std::ffi::{c_int, c_void};
    use std::mem::{size_of, MaybeUninit};

    const PROC_PIDTASKINFO: c_int = 4;

    #[repr(C)]
    struct ProcTaskInfo {
        pti_virtual_size: u64,
        pti_resident_size: u64,
        pti_total_user: u64,
        pti_total_system: u64,
        pti_threads_user: u64,
        pti_threads_system: u64,
        pti_policy: i32,
        pti_faults: i32,
        pti_pageins: i32,
        pti_cow_faults: i32,
        pti_messages_sent: i32,
        pti_messages_received: i32,
        pti_syscalls_mach: i32,
        pti_syscalls_unix: i32,
        pti_csw: i32,
        pti_threadnum: i32,
        pti_numrunning: i32,
        pti_priority: i32,
    }

    const _: () = assert!(size_of::<ProcTaskInfo>() == 96);

    extern "C" {
        fn getpid() -> c_int;
        fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buffer: *mut c_void, buffersize: c_int) -> c_int;
    }

    let mut info = MaybeUninit::<ProcTaskInfo>::zeroed();
    let expected = size_of::<ProcTaskInfo>();
    // SAFETY: `info` is a valid writable buffer of `expected` bytes matching `struct proc_taskinfo`.
    let ret = unsafe {
        proc_pidinfo(
            getpid(),
            PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast::<c_void>(),
            expected as c_int,
        )
    };
    if ret < 0 || ret as usize != expected {
        return false;
    }
    // SAFETY: `proc_pidinfo` returned `size_of::<ProcTaskInfo>()`, fully initializing `info`.
    let info = unsafe { info.assume_init() };
    info.pti_threadnum == 1
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn is_single_threaded_process() -> bool {
    false
}
