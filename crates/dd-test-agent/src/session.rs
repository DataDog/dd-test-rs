// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::api::{self, RequestContext, Settings};
use crate::ci::{self, Env, ProcessEnv, Tags};
use crate::codeowners::Codeowners;
use crate::config::Config;
use crate::event::{encode_payload, encode_payload_json, Kind, Metadata, Span};
use crate::ids::{new_id, now_nanos};
use crate::nextest;
use crate::read_cache::{self, ReadCache, Scope};
use crate::telemetry::{self, Telemetry};
use crate::transport::{Intake, Transport};
use crate::uploader::Uploader;
use dd_test_core::protocol::{
    AutoTestRetries, Bootstrap, EarlyFlakeDetection, Finish, Hello, Status, TestManagement, TestRecord,
};
use dd_test_core::{debug, warn};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

pub const FRAMEWORK: &str = "libtest";
const DEFAULT_ATTEMPT_TO_FIX_RETRIES: u32 = 20;
const EVENT_TAGS: [&str; 2] = ["test_framework:libtest", "event_type:test"];
const GITHUB_EVENT_PATH: &str = "GITHUB_EVENT_PATH";
/// Below the 5.1 MB limit of an uncompressed payload, with room for the uploader enrichment.
const MAX_FILE_PAYLOAD: usize = 4_000_000;
pub(crate) const INCOMPLETE_MESSAGE: &str = "The test binary exited before reporting all results";

#[derive(Default)]
pub(crate) struct Counts {
    passed: usize,
    failed: usize,
    skipped: usize,
}

impl Counts {
    pub(crate) fn add(&mut self, status: Status) {
        match status {
            Status::Pass => self.passed += 1,
            Status::Fail => self.failed += 1,
            Status::Skip => self.skipped += 1,
        }
    }

    pub(crate) fn status(&self) -> Status {
        if self.failed > 0 {
            Status::Fail
        } else if self.passed > 0 {
            Status::Pass
        } else {
            Status::Skip
        }
    }
}

struct SuiteState {
    id: u64,
    start: i64,
    end: i64,
    source_file: Option<String>,
    counts: Counts,
}

/// One test session: one test binary, or the run of a `cargo nextest run`.
pub struct AgentSession {
    uploader: Uploader,
    telemetry: Option<Arc<Telemetry>>,
    provider: String,
    service: String,
    module: String,
    command: String,
    working_directory: String,
    repo_root: PathBuf,
    codeowners: Option<Codeowners>,
    codeowners_cache: HashMap<String, Option<String>>,
    metadata: Metadata,
    common: Tags,
    session_id: u64,
    module_id: u64,
    start: i64,
    early_flake_detection: bool,
    test_management: bool,
    suites: BTreeMap<String, SuiteState>,
    counts: Counts,
    run: Option<nextest::Member>,
    finalizer: Cell<Option<nextest::Finalizer>>,
}

/// `ProcessEnv` without the variables that name a file the build has not declared.
struct SandboxedEnv<E>(E);

impl<E: Env> Env for SandboxedEnv<E> {
    fn get(&self, key: &str) -> Option<String> {
        if key == GITHUB_EVENT_PATH {
            return None;
        }
        self.0.get(key)
    }

    fn vars(&self) -> Vec<(String, String)> {
        self.0
            .vars()
            .into_iter()
            .filter(|(key, _)| key != GITHUB_EVENT_PATH)
            .collect()
    }

    fn is_set(&self, key: &str) -> bool {
        key != GITHUB_EVENT_PATH && self.0.is_set(key)
    }
}

impl AgentSession {
    pub fn start(hello: &Hello, config: Config) -> (AgentSession, Bootstrap) {
        let from_files = config.payloads_in_files;
        let working_dir = if from_files {
            PathBuf::new()
        } else {
            canonical(Path::new(&hello.working_dir))
        };
        let provider_tags = if from_files {
            ci::provider_tags(&SandboxedEnv(ProcessEnv))
        } else {
            ci::provider_tags(&ProcessEnv)
        };
        let nextest_run_id = std::env::var("NEXTEST_RUN_ID").ok();
        let cache = if from_files {
            None
        } else {
            Scope::select(&provider_tags, nextest_run_id.as_deref(), hello.parent_pid)
                .map(|scope| ReadCache::new(read_cache::default_dir(), &scope, &config, &hello.library_version))
        };
        let tags = if from_files {
            provider_tags
        } else {
            ci::collect(&ProcessEnv, provider_tags, &working_dir, cache.as_ref())
        };
        let repo_root = if from_files {
            PathBuf::new()
        } else {
            repo_root(tags.get("ci.workspace_path").map(String::as_str), &working_dir)
        };
        let codeowners = if from_files {
            None
        } else {
            Codeowners::discover(&repo_root)
        };
        let user_service = config.service.clone();
        let service = user_service
            .clone()
            .or_else(|| tags.get("git.repository_url").and_then(|url| repository_name(url)))
            .unwrap_or_else(|| hello.module.clone());
        let env = config.env.clone().unwrap_or_else(|| "none".to_string());

        let mut configurations = BTreeMap::new();
        configurations.insert("os.platform".to_string(), os_platform().to_string());
        configurations.insert("os.architecture".to_string(), std::env::consts::ARCH.to_string());
        if let Some(version) = os_version() {
            configurations.insert("os.version".to_string(), version);
        }
        configurations.insert("runtime.name".to_string(), "rustc".to_string());
        configurations.insert("runtime.version".to_string(), hello.rustc_version.clone());

        let mut common = config.tags.clone();
        common.extend(tags.clone());
        common.extend(configurations.clone());
        let bazel = Bazel::read(|key| std::env::var(key).ok());
        let (name, shard_tags) = bazel.describe(config.session_name.as_deref(), &tags, &hello.command);
        common.extend(shard_tags);
        for (key, value) in [
            ("_dd.origin", "ciapp-test"),
            ("language", "rust"),
            ("span.kind", "test"),
            ("component", FRAMEWORK),
            ("test.type", "test"),
            ("test.framework", FRAMEWORK),
            ("_dd.library_capabilities.auto_test_retries", "1"),
            ("_dd.library_capabilities.early_flake_detection", "1"),
            ("_dd.library_capabilities.test_management.quarantine", "1"),
            ("_dd.library_capabilities.test_management.disable", "1"),
            ("_dd.library_capabilities.test_management.attempt_to_fix", "5"),
        ] {
            common.insert(key.to_string(), value.to_string());
        }
        common.insert("test.framework_version".into(), hello.rustc_version.clone());
        common.insert("library_version".into(), hello.library_version.clone());
        common.insert("env".into(), env.clone());
        common.insert(
            "_dd.test.is_user_provided_service".into(),
            user_service.is_some().to_string(),
        );

        let context = RequestContext {
            service: service.clone(),
            env: env.clone(),
            repository_url: tags.get("git.repository_url").cloned().unwrap_or_default(),
            branch: tags
                .get("git.branch")
                .or_else(|| tags.get("git.tag"))
                .cloned()
                .unwrap_or_default(),
            sha: tags.get("git.commit.sha").cloned().unwrap_or_default(),
            commit_message: tags.get("git.commit.message").cloned().unwrap_or_default(),
            configurations,
            custom_configurations: config
                .tags
                .iter()
                .filter_map(|(key, value)| Some((key.strip_prefix("test.configuration.")?.to_string(), value.clone())))
                .collect(),
        };
        let transport = if from_files {
            None
        } else {
            match Transport::new(&config, cache.clone()) {
                Ok(transport) => Some(transport),
                Err(error) => {
                    warn!("test results will not be sent to Datadog: {error}");
                    None
                }
            }
        };
        let telemetry = if from_files {
            None
        } else {
            Telemetry::start(&config, &service, &env, &hello.rustc_version, &hello.library_version).map(Arc::new)
        };
        let mut bootstrap = match &transport {
            Some(transport) => load_features(
                transport,
                cache.as_ref(),
                telemetry.as_deref(),
                &context,
                &config,
                &hello.module,
            ),
            None => Bootstrap::default(),
        };
        if !from_files {
            bootstrap.repo_root = Some(repo_root.to_string_lossy().to_string());
            bootstrap.runner_attempt = nextest::runner_attempt(hello);
        }

        let working_directory = if from_files {
            file_working_directory(&hello.working_dir, tags.get("ci.workspace_path").map(String::as_str))
        } else {
            relative_directory(&repo_root, &working_dir)
        };
        let metadata = Metadata {
            runtime_id: format!("{:016x}{:016x}", new_id(), new_id()),
            library_version: hello.library_version.clone(),
            env,
            session_name: name,
        };
        let session_id = new_id();
        let uploader = if from_files {
            Uploader::start(file_sink(&config, session_id, &metadata))
        } else {
            Uploader::start({
                let telemetry = telemetry.clone();
                let metadata = metadata.clone();
                move |spans| {
                    upload(transport.as_ref(), telemetry.as_deref(), &metadata, &spans);
                }
            })
        };
        let session = AgentSession {
            uploader,
            telemetry,
            provider: tags
                .get("ci.provider.name")
                .cloned()
                .unwrap_or_else(|| "unsupported".to_string()),
            service,
            module: hello.module.clone(),
            command: hello.command.clone(),
            working_directory,
            repo_root,
            codeowners,
            codeowners_cache: HashMap::new(),
            metadata,
            common,
            session_id,
            module_id: new_id(),
            start: now_nanos(),
            early_flake_detection: bootstrap.early_flake_detection.is_some(),
            test_management: bootstrap.test_management.is_some(),
            suites: BTreeMap::new(),
            counts: Counts::default(),
            run: None,
            finalizer: Cell::new(None),
        };
        (session, bootstrap)
    }

    /// Joins the `cargo nextest run` this binary is part of, when it is one, so
    /// that the whole run is reported as one session. Runs after `Bootstrap`,
    /// before any test is reported.
    pub fn join_run(&mut self, hello: &Hello) {
        let has_codeowner = self.codeowners.is_some();
        let context = || nextest::Context {
            service: self.service.clone(),
            env: self.metadata.env.clone(),
            library_version: hello.library_version.clone(),
            rustc_version: hello.rustc_version.clone(),
            command: self.command.clone(),
            session_name: self.metadata.session_name.clone(),
            provider: self.provider.clone(),
            early_flake_detection: self.early_flake_detection,
            test_management: self.test_management,
            has_codeowner,
            common: self.common.clone(),
        };
        let Some(run) = nextest::join(
            hello,
            &self.module,
            &self.repo_root,
            &self.metadata.runtime_id,
            self.start,
            context,
        ) else {
            return;
        };
        self.working_directory = run.working_directory().to_string();
        self.session_id = run.session_id();
        self.module_id = run.module_id();
        self.run = Some(run);
    }

    /// The `test.codeowners` tag of the file a test lives in, looked up once per file.
    fn codeowners_for(&mut self, source_file: &str) -> Option<String> {
        if let Some(tag) = self.codeowners_cache.get(source_file) {
            return tag.clone();
        }
        let tag = codeowners_tag(self.codeowners.as_ref(), source_file);
        self.codeowners_cache.insert(source_file.to_string(), tag.clone());
        tag
    }

    pub fn record(&mut self, record: TestRecord) {
        let resource = format!("{}.{}", record.suite, record.name);
        let mut span = Span::new(Kind::Test, "libtest.test", &resource, &self.service, record.start);
        span.trace_id = record.trace_id;
        span.span_id = record.span_id;
        span.session_id = self.session_id;
        span.module_id = self.module_id;
        span.duration = record.duration;
        span.meta = self.common.clone();
        span.set("test.module", self.module.clone());
        span.set("test.command", self.command.clone());
        span.set("test.working_directory", self.working_directory.clone());
        span.set("test.suite", record.suite.clone());
        span.set("test.name", record.name.clone());
        if let Some(file) = &record.source_file {
            span.set("test.source.file", file.clone());
            span.set_metric("test.source.start", record.start_line as f64);
            span.set_metric("test.source.end", record.end_line as f64);
            if let Some(tag) = self.codeowners_for(file) {
                span.set("test.codeowners", tag);
            }
        }
        span.set_metric("_dd.top_level", 1.0);
        if let Some(t) = &self.telemetry {
            t.count("event_created", &EVENT_TAGS);
            let tags = event_finished_tags(&record.tags);
            t.count("event_finished", &tags.iter().map(String::as_str).collect::<Vec<_>>());
        }
        span.meta.extend(record.tags);
        if let Some(error) = record.error {
            span.error = true;
            span.set("error.type", error.kind);
            span.set("error.message", error.message);
            if let Some(stack) = error.stack {
                span.set("error.stack", stack);
            }
        }

        let end = record.start + record.duration;
        let suite_id = self.run.as_ref().map(|run| run.suite_id(&record.suite));
        if let (Some(run), Some(outcome)) = (&mut self.run, record.outcome) {
            run.observe(&record.suite, outcome);
        }
        let source_file = record.source_file;
        let suite = self.suites.entry(record.suite).or_insert_with(|| SuiteState {
            id: suite_id.unwrap_or_else(new_id),
            start: span.start,
            end,
            source_file: None,
            counts: Counts::default(),
        });
        if suite.source_file.is_none() {
            suite.source_file = source_file;
        }
        suite.start = suite.start.min(span.start);
        suite.end = suite.end.max(end);
        span.suite_id = suite.id;
        if let Some(outcome) = record.outcome {
            suite.counts.add(outcome);
            self.counts.add(outcome);
        }
        self.uploader.send(span);
    }

    /// Reports suites, module and session, then sends everything. `None` means
    /// the test binary exited without finishing, so the session fails. A
    /// `cargo nextest run` reports the whole run instead, from `close`.
    pub fn finish(&mut self, finish: Option<Finish>) {
        // Before sending the test events, so the run does not include the time
        // its uploads take.
        let end = now_nanos();
        let has_codeowner = self.codeowners.is_some();
        if let Some(run) = self.run.take() {
            self.uploader.close();
            let suites = std::mem::take(&mut self.suites)
                .into_iter()
                .map(|(name, suite)| {
                    let codeowners = suite.source_file.as_deref().and_then(|file| self.codeowners_for(file));
                    nextest::SuiteEntry {
                        name,
                        start: suite.start,
                        end: suite.end,
                        source_file: suite.source_file,
                        codeowners,
                    }
                })
                .collect();
            let faulty = finish.is_some_and(|f| f.efd_faulty);
            self.finalizer
                .set(Some(run.finish(end, suites, finish.is_some(), faulty)));
            return;
        }
        let complete = finish.is_some();
        let status = if complete { self.counts.status() } else { Status::Fail };
        let suites = std::mem::take(&mut self.suites);
        for (name, suite) in suites {
            let mut span = self.container(Kind::Suite, "libtest.test_suite", &format!("libtest.test_suite.{name}"));
            span.start = suite.start;
            span.duration = (suite.end - suite.start).max(0);
            span.suite_id = suite.id;
            span.set("test.suite", name);
            if let Some(file) = &suite.source_file {
                span.set("test.source.file", file.clone());
                if let Some(tag) = self.codeowners_for(file) {
                    span.set("test.codeowners", tag);
                }
            }
            set_status(&mut span, suite.counts.status());
            self.uploader.send(span);
            container_events(self.telemetry.as_deref(), "event_type:suite", false, has_codeowner);
        }
        for (kind, name, resource) in [
            (
                Kind::Module,
                "libtest.test_module",
                format!("libtest.test_module.{}", self.module),
            ),
            (
                Kind::Session,
                "libtest.test_session",
                format!("libtest.test_session.{}", self.command),
            ),
        ] {
            let mut span = self.container(kind, name, &resource);
            span.duration = (end - self.start).max(0);
            set_status(&mut span, status);
            if !complete {
                span.set("error.message", INCOMPLETE_MESSAGE);
            }
            let faulty = finish.is_some_and(|f| f.efd_faulty);
            set_container_tags(&mut span, self.early_flake_detection, faulty, self.test_management);
            self.uploader.send(span);
            let event_type = if kind == Kind::Module {
                "event_type:module"
            } else {
                "event_type:session"
            };
            container_events(self.telemetry.as_deref(), event_type, faulty, has_codeowner);
        }
        if let Some(t) = &self.telemetry {
            let provider = format!("provider:{}", self.provider);
            t.count("test_session", &[provider.as_str()]);
        }
        self.uploader.close();
    }

    /// Leaves a `cargo nextest run` without reporting this process, so the run
    /// does not count it as an unfinished test. The finalizer of the run keeps
    /// its role, and this process takes it over when it is gone.
    pub fn cancel(&mut self) {
        if let Some(run) = self.run.take() {
            self.finalizer.set(Some(run.withdraw()));
        }
    }

    /// Flushes telemetry, then reports the run when this process has to. Runs
    /// after the test binary was told its results are delivered, so a slow
    /// telemetry endpoint or upload does not hold it up.
    pub fn close(&self) {
        if let Some(t) = &self.telemetry {
            t.stop();
        }
        if let Some(finalizer) = self.finalizer.take() {
            finalizer.run();
        }
    }

    fn container(&self, kind: Kind, name: &str, resource: &str) -> Span {
        let mut span = Span::new(kind, name, resource, &self.service, self.start);
        span.session_id = self.session_id;
        span.module_id = self.module_id;
        span.meta = self.common.clone();
        span.meta.remove("span.kind");
        span.set("test.module", self.module.clone());
        span.set("test.command", self.command.clone());
        span.set("test.working_directory", self.working_directory.clone());
        span.set_metric("_dd.top_level", 1.0);
        span
    }
}

pub(crate) fn container_events(telemetry: Option<&Telemetry>, event_type: &str, efd_faulty: bool, has_codeowner: bool) {
    let Some(t) = telemetry else { return };
    let (created, finished) = container_event_tags(event_type, efd_faulty, has_codeowner);
    t.count("event_created", &created);
    t.count("event_finished", &finished);
}

/// The `test.codeowners` tag of a source file. The harness reports a file of the
/// repository relative to its root, and a file outside it as it found it.
fn codeowners_tag(codeowners: Option<&Codeowners>, source_file: &str) -> Option<String> {
    if Path::new(source_file).is_absolute() {
        return None;
    }
    codeowners?.owners_tag(source_file)
}

/// The tags of the `event_created` and `event_finished` metrics of a container.
fn container_event_tags(event_type: &str, efd_faulty: bool, has_codeowner: bool) -> (Vec<&str>, Vec<&str>) {
    let mut created = vec!["test_framework:libtest", event_type];
    let mut finished = created.clone();
    // Only the session counts, so that the run reports the tag once.
    if has_codeowner && event_type == "event_type:session" {
        created.push("has_codeowner:true");
        finished.push("has_codeowner:true");
    }
    if efd_faulty && event_type == "event_type:session" {
        finished.push("early_flake_detection_abort_reason:faulty");
    }
    (created, finished)
}

/// The tags of suites, modules and sessions that do not depend on their status.
pub(crate) fn set_container_tags(span: &mut Span, early_flake_detection: bool, faulty: bool, test_management: bool) {
    span.set("test.itr.tests_skipping.enabled", "false");
    span.set("test.code_coverage.enabled", "false");
    if early_flake_detection {
        span.set("test.early_flake.enabled", "true");
        if faulty {
            span.set("test.early_flake.abort_reason", "faulty");
        }
    }
    if test_management {
        span.set("test.test_management.enabled", "true");
    }
}

/// The directory an event reports, relative to the root of the repository.
pub(crate) fn relative_directory(repo_root: &Path, dir: &Path) -> String {
    dir.strip_prefix(repo_root)
        .map(|path| path.to_string_lossy().to_string())
        .ok()
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| ".".to_string())
}

pub(crate) fn upload(
    transport: Option<&Transport>,
    telemetry: Option<&Telemetry>,
    metadata: &Metadata,
    spans: &[Span],
) -> usize {
    let Some(transport) = transport else { return 0 };
    if transport.is_unreachable(Intake::TestCycle) {
        debug!("dropped {} events, Datadog is unreachable", spans.len());
        return 0;
    }
    let payload = encode_payload(metadata, spans);
    let started = Instant::now();
    let result = transport.post(
        Intake::TestCycle,
        "/api/v2/citestcycle",
        "application/msgpack",
        &payload,
        true,
    );
    if let Some(t) = telemetry {
        let endpoint = "endpoint:test_cycle";
        t.count("endpoint_payload.requests", &[endpoint, "rq_compressed:true"]);
        t.distribution(
            "endpoint_payload.requests_ms",
            started.elapsed().as_secs_f64() * 1000.0,
            &[endpoint],
        );
        t.distribution("endpoint_payload.bytes", payload.len() as f64, &[endpoint]);
        t.distribution("endpoint_payload.events_count", spans.len() as f64, &[endpoint]);
        if let Err(error) = &result {
            let mut tags = telemetry::error_tags(error.status);
            tags.insert(0, endpoint.to_string());
            t.count(
                "endpoint_payload.requests_errors",
                &tags.iter().map(String::as_str).collect::<Vec<_>>(),
            );
        }
    }
    match result {
        Ok(_) => {
            debug!("sent {} events ({} bytes)", spans.len(), payload.len());
            spans.len()
        }
        Err(error) => {
            warn!("could not send test results to Datadog: {error}");
            0
        }
    }
}

fn event_finished_tags(tags: &BTreeMap<String, String>) -> Vec<String> {
    let mut finished: Vec<String> = EVENT_TAGS.iter().map(|t| t.to_string()).collect();
    for (tag, metric) in [
        ("test.is_new", "is_new:true"),
        ("test.is_retry", "is_retry:true"),
        ("test.test_management.is_attempt_to_fix", "is_attempt_to_fix:true"),
        ("test.test_management.is_quarantined", "is_quarantined:true"),
        ("test.test_management.is_test_disabled", "is_disabled:true"),
        ("test.has_failed_all_retries", "has_failed_all_retries:true"),
    ] {
        if tags.get(tag).is_some_and(|v| v == "true") {
            finished.push(metric.to_string());
        }
    }
    if let Some(reason) = tags.get("test.retry_reason") {
        finished.push(format!("retry_reason:{reason}"));
    }
    if tags.get("test.early_flake.abort_reason").is_some_and(|v| v == "slow") {
        finished.push("early_flake_detection_abort_reason:slow".to_string());
    }
    finished
}

/// `DD_TEST_SESSION_NAME`, else the test command, prefixed with the CI job name
/// when there is one, like the other Test Optimization libraries.
fn session_name(configured: Option<&str>, tags: &Tags, command: &str) -> String {
    match (configured, tags.get("ci.job.name")) {
        (Some(name), _) => name.to_string(),
        (None, Some(job)) => format!("{job}-{command}"),
        (None, None) => command.to_string(),
    }
}

/// The target `bazel test` runs in this process, with the shard it was given.
struct Bazel {
    target: Option<String>,
    shard: Option<(u32, u32)>,
}

impl Bazel {
    fn read(get: impl Fn(&str) -> Option<String>) -> Bazel {
        let value = |key: &str| get(key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let total = value("TEST_TOTAL_SHARDS").and_then(|v| v.parse::<u32>().ok());
        let index = value("TEST_SHARD_INDEX").and_then(|v| v.parse::<u32>().ok());
        let shard = match (index, total) {
            (Some(index), Some(total)) if total >= 2 && index < total => Some((index + 1, total)),
            _ => None,
        };
        Bazel {
            target: value("TEST_TARGET"),
            shard,
        }
    }

    /// The session name, and the tags that describe the shard it ran.
    fn describe(&self, configured: Option<&str>, tags: &Tags, command: &str) -> (String, Tags) {
        let shard_tags = match self.shard {
            Some((index, total)) => Tags::from([
                ("bazel.shard.index".to_string(), index.to_string()),
                ("bazel.shard.total".to_string(), total.to_string()),
            ]),
            None => Tags::new(),
        };
        let name = match (configured, self.target.as_deref()) {
            (Some(name), _) => name.to_string(),
            (None, Some(target)) => match self.shard {
                Some((index, total)) => format!("{target} (shard {index}/{total})"),
                None => target.to_string(),
            },
            (None, None) => session_name(None, tags, command),
        };
        (name, shard_tags)
    }
}

/// The directory an event reports for a test that runs in a sandbox of its own.
fn file_working_directory(working_dir: &str, workspace: Option<&str>) -> String {
    let path = Path::new(working_dir);
    if path.is_relative() {
        let relative = working_dir.replace('\\', "/");
        return if relative.is_empty() { ".".to_string() } else { relative };
    }
    match workspace.and_then(|workspace| path.strip_prefix(workspace).ok()) {
        Some(relative) if !relative.as_os_str().is_empty() => relative.to_string_lossy().replace('\\', "/"),
        _ => ".".to_string(),
    }
}

/// Writes every batch to the outputs directory, for a build that runs without network.
fn file_sink(config: &Config, session_id: u64, metadata: &Metadata) -> impl FnMut(Vec<Span>) + Send + 'static {
    let outputs = config.outputs_dir.clone();
    let target_metadata = config.bazel_target_metadata_file.clone();
    let metadata = metadata.clone();
    let mut started = false;
    let mut seq = 0u64;
    move |spans: Vec<Span>| {
        let Some(outputs) = outputs.as_deref() else { return };
        if spans.is_empty() {
            return;
        }
        let dir = outputs.join("payloads").join("tests");
        if !started {
            started = true;
            if let Err(error) = std::fs::create_dir_all(&dir) {
                warn!("could not create {}: {error}", dir.display());
            }
            if let Some(source) = &target_metadata {
                stage_target_metadata(outputs, source);
            }
        }
        write_spans(&dir, session_id, &metadata, &mut seq, spans, MAX_FILE_PAYLOAD);
    }
}

/// Writes `spans` as one payload, split in half until each payload fits in `limit`.
fn write_spans(dir: &Path, session_id: u64, metadata: &Metadata, seq: &mut u64, spans: Vec<Span>, limit: usize) {
    if spans.is_empty() {
        return;
    }
    let payload = encode_payload_json(metadata, &spans);
    if payload.len() > limit {
        if spans.len() > 1 {
            let mut spans = spans;
            let second = spans.split_off(spans.len() / 2);
            write_spans(dir, session_id, metadata, seq, spans, limit);
            write_spans(dir, session_id, metadata, seq, second, limit);
            return;
        }
        warn!(
            "a payload of {} bytes is above {limit}, it may not be uploaded",
            payload.len()
        );
    }
    *seq += 1;
    let name = format!("span_events_{session_id:016x}_{seq}.json");
    if let Err(error) = write_atomically(dir, &name, &payload) {
        warn!("could not write {name}: {error}");
    }
}

fn stage_target_metadata(outputs: &Path, source: &Path) {
    let contents = match std::fs::read(source) {
        Ok(contents) => contents,
        Err(error) => {
            warn!("could not read {}: {error}", source.display());
            return;
        }
    };
    if let Err(error) = write_atomically(outputs, "bazel_target_metadata.json", &contents) {
        warn!("could not stage the Bazel target metadata: {error}");
    }
}

/// Writes `contents` under `name`, through a file a reader never sees half-written.
fn write_atomically(dir: &Path, name: &str, contents: &[u8]) -> std::io::Result<()> {
    let temp = dir.join(format!(".{name}.{:x}.tmp", new_id()));
    let written = std::fs::write(&temp, contents).and_then(|()| std::fs::rename(&temp, dir.join(name)));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

pub(crate) fn set_status(span: &mut Span, status: Status) {
    span.set("test.status", status.as_str());
    span.error = status == Status::Fail;
}

fn load_features(
    transport: &Transport,
    cache: Option<&ReadCache>,
    telemetry: Option<&Telemetry>,
    context: &RequestContext,
    config: &Config,
    module: &str,
) -> Bootstrap {
    let settings = match api::fetch_settings(transport, cache, context, telemetry) {
        Ok(settings) => settings,
        Err(error) => {
            warn!("could not fetch Test Optimization settings, features are disabled: {error}");
            Settings::default()
        }
    };
    debug!("settings: {settings:?}");
    let auto_test_retries =
        (settings.flaky_test_retries_enabled && config.flaky_retry_enabled).then_some(AutoTestRetries {
            retries: config.flaky_retry_count,
            budget: config.total_flaky_retry_count,
        });
    let want_efd =
        settings.early_flake_detection.enabled && settings.known_tests_enabled && config.early_flake_detection_enabled;
    let want_tm =
        settings.test_management.enabled && config.test_management_enabled && !context.repository_url.is_empty();

    let (known, properties) = std::thread::scope(|scope| {
        let known = want_efd.then(|| scope.spawn(|| api::fetch_known_tests(transport, cache, context, telemetry)));
        let properties =
            want_tm.then(|| scope.spawn(|| api::fetch_test_management(transport, cache, context, telemetry)));
        (known.map(join), properties.map(join))
    });

    let early_flake_detection = match known {
        Some(Ok(known)) if !known.is_empty() => Some(EarlyFlakeDetection {
            buckets: settings.early_flake_detection.slow_test_retries.clone(),
            faulty_session_threshold: settings.early_flake_detection.faulty_session_threshold,
            known_tests: known
                .into_iter()
                .filter(|k| k.module == module)
                .map(|k| (k.suite, k.name))
                .collect(),
        }),
        Some(Ok(_)) => {
            debug!("known tests response is empty, early flake detection is disabled");
            None
        }
        Some(Err(error)) => {
            warn!("could not fetch known tests, early flake detection is disabled: {error}");
            None
        }
        None => None,
    };
    let test_management = match properties {
        Some(Ok(properties)) if !properties.is_empty() => Some(TestManagement {
            attempt_to_fix_retries: config
                .attempt_to_fix_retries
                .or(settings.test_management.attempt_to_fix_retries)
                .unwrap_or(DEFAULT_ATTEMPT_TO_FIX_RETRIES),
            tests: properties
                .into_iter()
                .filter(|(k, _)| k.module == module)
                .map(|(k, p)| ((k.suite, k.name), p))
                .collect(),
        }),
        Some(Ok(_)) => {
            debug!("test management response is empty, Test Management is disabled");
            None
        }
        Some(Err(error)) => {
            warn!("could not fetch Test Management properties, Test Management is disabled: {error}");
            None
        }
        None => None,
    };
    Bootstrap {
        repo_root: None,
        runner_attempt: None,
        auto_test_retries,
        early_flake_detection,
        test_management,
    }
}

fn join<T>(handle: std::thread::ScopedJoinHandle<'_, Result<T, String>>) -> Result<T, String> {
    handle
        .join()
        .unwrap_or_else(|_| Err("request thread panicked".to_string()))
}

/// The CI workspace when the tests run inside it, else the working directory.
fn repo_root(workspace: Option<&str>, working_dir: &Path) -> PathBuf {
    workspace
        .map(|root| canonical(Path::new(root)))
        .filter(|root| working_dir.starts_with(root))
        .unwrap_or_else(|| working_dir.to_path_buf())
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn repository_name(url: &str) -> Option<String> {
    let trimmed = url.trim_end_matches('/').trim_end_matches(".git");
    let name = trimmed.rsplit(['/', ':']).next()?;
    (!name.is_empty()).then(|| name.to_string())
}

fn os_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

#[cfg(unix)]
fn os_version() -> Option<String> {
    let mut uts = std::mem::MaybeUninit::<libc::utsname>::zeroed();
    if unsafe { libc::uname(uts.as_mut_ptr()) } != 0 {
        return None;
    }
    let release = unsafe { uts.assume_init() }.release;
    let version = unsafe { std::ffi::CStr::from_ptr(release.as_ptr()) }
        .to_string_lossy()
        .trim()
        .to_string();
    (!version.is_empty()).then_some(version)
}

#[cfg(not(unix))]
fn os_version() -> Option<String> {
    let output = std::process::Command::new("uname").arg("-r").output().ok()?;
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !version.is_empty()).then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn names_sessions_like_other_libraries() {
        let mut tags = Tags::new();
        assert_eq!(session_name(None, &tags, "cargo test"), "cargo test");
        tags.insert("ci.job.name".into(), "unit".into());
        assert_eq!(session_name(None, &tags, "cargo test"), "unit-cargo test");
        assert_eq!(session_name(Some("custom"), &tags, "cargo test"), "custom");
    }

    struct MapEnv(Tags);

    impl Env for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }

        fn vars(&self) -> Vec<(String, String)> {
            self.0.clone().into_iter().collect()
        }
    }

    #[test]
    fn reads_no_github_event_file_in_file_mode() {
        let dir = temp("event");
        let event = dir.join("event.json");
        std::fs::write(
            &event,
            r#"{"number":7,"pull_request":{"head":{"sha":"head"},"base":{"ref":"main","sha":"base"}}}"#,
        )
        .unwrap();
        let mut vars = Tags::new();
        vars.insert("GITHUB_SHA".into(), "abc".into());
        vars.insert("GITHUB_REPOSITORY".into(), "DataDog/dd-test-rs".into());
        vars.insert("GITHUB_EVENT_PATH".into(), event.to_string_lossy().to_string());

        let tags = ci::provider_tags(&SandboxedEnv(MapEnv(vars.clone())));
        assert_eq!(tags["ci.provider.name"], "github");
        assert_eq!(tags["git.commit.sha"], "abc");
        assert!(!tags.contains_key("pr.number"), "{tags:?}");
        assert!(!tags.contains_key("git.pull_request.base_branch"));

        let read = ci::provider_tags(&MapEnv(vars));
        assert_eq!(
            read["pr.number"], "7",
            "the file the sandbox hides names the pull request"
        );
        assert_eq!(read["git.pull_request.base_branch"], "main");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn bazel(vars: &[(&str, &str)]) -> Bazel {
        let map: BTreeMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Bazel::read(|key| map.get(key).cloned())
    }

    #[test]
    fn names_sessions_after_the_bazel_target() {
        let mut tags = Tags::new();
        tags.insert("ci.job.name".into(), "unit".into());
        let describe =
            |vars: &[(&str, &str)], configured: Option<&str>| bazel(vars).describe(configured, &tags, "bazel test");
        assert_eq!(
            Bazel::read(|_| None).describe(None, &Tags::new(), "bazel test").0,
            "bazel test",
            "without a job name the command names the session"
        );
        assert_eq!(describe(&[], None).0, "unit-bazel test");
        assert_eq!(
            describe(&[("TEST_TARGET", "//crates/a:test")], None).0,
            "//crates/a:test"
        );
        assert_eq!(
            describe(&[("TEST_TARGET", "//crates/a:test")], Some("custom")).0,
            "custom"
        );
        assert_eq!(
            describe(
                &[
                    ("TEST_TARGET", "//crates/a:test"),
                    ("TEST_TOTAL_SHARDS", "3"),
                    ("TEST_SHARD_INDEX", "1"),
                ],
                None
            )
            .0,
            "//crates/a:test (shard 2/3)",
            "shards are numbered from one"
        );
        assert_eq!(
            describe(&[("TEST_TOTAL_SHARDS", "3"), ("TEST_SHARD_INDEX", "0")], None).0,
            "unit-bazel test",
            "a shard without a target keeps the name of the job"
        );
    }

    #[test]
    fn tags_the_shard_of_a_bazel_target() {
        let (name, shard) = bazel(&[
            ("TEST_TARGET", "//a:test"),
            ("TEST_TOTAL_SHARDS", "2"),
            ("TEST_SHARD_INDEX", "1"),
        ])
        .describe(None, &Tags::new(), "bazel test");
        assert_eq!(name, "//a:test (shard 2/2)");
        assert_eq!(shard["bazel.shard.index"], "2");
        assert_eq!(shard["bazel.shard.total"], "2");

        let (name, shard) = bazel(&[("TEST_TOTAL_SHARDS", "4"), ("TEST_SHARD_INDEX", "0")]).describe(
            Some("custom"),
            &Tags::new(),
            "bazel test",
        );
        assert_eq!(name, "custom", "the name the user set wins");
        assert_eq!(shard["bazel.shard.index"], "1");
        assert_eq!(shard["bazel.shard.total"], "4");

        for vars in [
            [("TEST_TOTAL_SHARDS", "1"), ("TEST_SHARD_INDEX", "0")],
            [("TEST_TOTAL_SHARDS", "0"), ("TEST_SHARD_INDEX", "0")],
            [("TEST_TOTAL_SHARDS", "3"), ("TEST_SHARD_INDEX", "3")],
            [("TEST_TOTAL_SHARDS", "3"), ("TEST_SHARD_INDEX", "-1")],
            [("TEST_TOTAL_SHARDS", "3"), ("TEST_SHARD_INDEX", "first")],
            [("TEST_TOTAL_SHARDS", "3"), ("TEST_SHARD_INDEX", "")],
            [("TEST_TOTAL_SHARDS", "3"), ("TEST_SHARD_INDEX", "9")],
        ] {
            let (name, shard) = bazel(&vars).describe(None, &Tags::new(), "bazel test");
            assert_eq!(name, "bazel test", "{vars:?}");
            assert!(shard.is_empty(), "{vars:?}");
        }
    }

    #[test]
    fn reports_a_working_directory_without_the_sandbox() {
        assert_eq!(file_working_directory("crates/a", None), "crates/a");
        assert_eq!(file_working_directory("", None), ".");
        assert_eq!(file_working_directory("crates\\a", None), "crates/a");
        assert_eq!(file_working_directory("/sandbox/ws", Some("/sandbox/ws")), ".");
        assert_eq!(
            file_working_directory("/sandbox/ws/crates/a", Some("/sandbox/ws")),
            "crates/a"
        );
        assert_eq!(
            file_working_directory("/sandbox/ws/crates/a", None),
            ".",
            "an absolute path the workspace does not hold is not reported"
        );
        assert_eq!(file_working_directory("/sandbox/other", Some("/sandbox/ws")), ".");
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dd-test-session-{name}-{:x}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn hello(working_dir: &Path) -> Hello {
        Hello {
            module: "m".into(),
            crate_name: "c".into(),
            binary: "b".into(),
            rustc_version: "1.88.0".into(),
            library_version: "0.0.0".into(),
            command: "bazel test //crates/a:test".into(),
            working_dir: working_dir.to_string_lossy().to_string(),
            parent_pid: None,
        }
    }

    fn file_mode_config(outputs: &Path, target_metadata: Option<&Path>) -> Config {
        let outputs = outputs.to_string_lossy().to_string();
        let target_metadata = target_metadata.map(Path::to_path_buf);
        Config::from_lookup(move |key| match key {
            "DD_TEST_OPTIMIZATION_PAYLOADS_IN_FILES" => Some("true".to_string()),
            "TEST_UNDECLARED_OUTPUTS_DIR" => Some(outputs.clone()),
            "DD_TEST_OPTIMIZATION_BAZEL_TARGET_METADATA_FILE" => target_metadata
                .as_deref()
                .map(|path| path.to_string_lossy().to_string()),
            _ => None,
        })
    }

    fn test_record() -> TestRecord {
        TestRecord {
            trace_id: 1,
            span_id: 2,
            suite: "s".into(),
            name: "t".into(),
            source_file: Some("src/lib.rs".into()),
            start_line: 1,
            end_line: 2,
            start: now_nanos(),
            duration: 1_000_000,
            tags: BTreeMap::new(),
            error: None,
            outcome: Some(Status::Pass),
        }
    }

    fn payload_files(outputs: &Path) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(outputs.join("payloads").join("tests"))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        paths
    }

    fn payload_events(outputs: &Path) -> Vec<serde_json::Value> {
        payload_files(outputs)
            .iter()
            .flat_map(|path| {
                let payload: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                assert_eq!(payload["version"], 1, "{}", path.display());
                payload["events"].as_array().unwrap().clone()
            })
            .collect()
    }

    #[test]
    fn writes_the_results_of_a_file_mode_session() {
        let dir = temp("files");
        let (mut session, bootstrap) = AgentSession::start(&hello(&dir), file_mode_config(&dir, None));
        assert_eq!(bootstrap.repo_root, None, "a file mode session reads no repository");
        assert!(session.telemetry.is_none());
        session.record(test_record());
        session.finish(Some(Finish::default()));

        let events = payload_events(&dir);
        let types: Vec<&str> = events.iter().map(|event| event["type"].as_str().unwrap()).collect();
        assert_eq!(types, ["test", "test_suite_end", "test_module_end", "test_session_end"]);
        let names: Vec<String> = payload_files(&dir)
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(
            names
                .iter()
                .all(|name| name.starts_with("span_events_") && name.ends_with(".json")),
            "{names:?}"
        );
        assert!(!dir.join("bazel_target_metadata.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_a_payload_for_every_batch() {
        let dir = temp("files-batches");
        let source = dir.join("target.json");
        std::fs::write(&source, r#"{"target":"//crates/a:test"}"#).unwrap();
        let (mut session, _) = AgentSession::start(&hello(&dir), file_mode_config(&dir, Some(&source)));
        for _ in 0..=crate::uploader::FLUSH_EVENTS {
            session.record(test_record());
        }
        session.finish(Some(Finish::default()));

        assert!(payload_files(&dir).len() >= 2, "a payload per batch");
        assert_eq!(
            payload_events(&dir).len(),
            crate::uploader::FLUSH_EVENTS + 4,
            "every test and its session, module and suite"
        );
        let staged = dir.join("bazel_target_metadata.json");
        assert_eq!(
            std::fs::read_to_string(&staged).unwrap(),
            r#"{"target":"//crates/a:test"}"#
        );
        assert!(
            std::fs::symlink_metadata(&staged).unwrap().is_file(),
            "the metadata is copied, not linked"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_the_payloads_without_a_target_metadata_file() {
        let dir = temp("files-metadata-missing");
        let source = dir.join("absent.json");
        let (mut session, _) = AgentSession::start(&hello(&dir), file_mode_config(&dir, Some(&source)));
        session.record(test_record());
        session.finish(Some(Finish::default()));

        assert_eq!(payload_events(&dir).len(), 4, "the payloads are written anyway");
        assert!(!dir.join("bazel_target_metadata.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn session_metadata() -> Metadata {
        Metadata {
            runtime_id: "0".repeat(32),
            library_version: "0.0.0".into(),
            env: "none".into(),
            session_name: "session".into(),
        }
    }

    fn large_spans(count: usize) -> Vec<Span> {
        (0..count)
            .map(|i| {
                let mut span = Span::new(Kind::Test, &format!("libtest.test.{i}"), "s.t", "svc", 0);
                span.set("test.parameter.value", "x".repeat(2_000));
                span
            })
            .collect()
    }

    fn read_payloads(dir: &Path) -> Vec<Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| std::fs::read(entry.path()).unwrap())
            .collect()
    }

    #[test]
    fn splits_a_payload_that_is_too_big() {
        let dir = temp("payload-split");
        let mut seq = 0;
        write_spans(&dir, 1, &session_metadata(), &mut seq, large_spans(8), 10_000);

        assert!(seq > 1, "an oversized batch becomes several payloads");
        let mut events = 0;
        for payload in read_payloads(&dir) {
            assert!(payload.len() <= 10_000, "a payload of {} bytes", payload.len());
            let payload: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            events += payload["events"].as_array().unwrap().len();
        }
        assert_eq!(events, 8, "splitting keeps every event");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_the_payload_of_a_single_span_that_is_too_big() {
        let dir = temp("payload-split-single");
        let mut seq = 0;
        write_spans(&dir, 1, &session_metadata(), &mut seq, large_spans(1), 100);

        assert_eq!(seq, 1, "the event is written whatever its size");
        let sizes: Vec<usize> = read_payloads(&dir).iter().map(Vec::len).collect();
        assert_eq!(sizes.len(), 1);
        assert!(sizes[0] > 100, "{sizes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolves_symlinks_in_the_ci_workspace_path() {
        let dir = std::env::temp_dir().join(format!("dd-test-root-{:x}", new_id()));
        let workspace = dir.join("workspace");
        let member = workspace.join("member");
        std::fs::create_dir_all(&member).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&workspace, &link).unwrap();
        let member = member.canonicalize().unwrap();
        let workspace = workspace.canonicalize().unwrap();

        assert_eq!(repo_root(link.to_str(), &member), workspace);
        assert_eq!(repo_root(dir.join("other").to_str(), &member), member);
        assert_eq!(repo_root(None, &member), member);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reads_the_os_release_like_uname() {
        let output = std::process::Command::new("uname")
            .arg("-r")
            .env_remove("UNAME_RELEASE")
            .env_remove("UNAME_r")
            .output()
            .unwrap();
        let expected = String::from_utf8_lossy(&output.stdout).trim().to_string();
        assert!(output.status.success());
        assert_eq!(os_version().as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn the_code_owner_tag_marks_the_session_only() {
        let (created, finished) = container_event_tags("event_type:session", false, true);
        assert_eq!(
            created,
            ["test_framework:libtest", "event_type:session", "has_codeowner:true"]
        );
        assert_eq!(
            finished,
            ["test_framework:libtest", "event_type:session", "has_codeowner:true"]
        );

        for event_type in ["event_type:suite", "event_type:module"] {
            let (created, finished) = container_event_tags(event_type, false, true);
            assert_eq!(created, ["test_framework:libtest", event_type]);
            assert_eq!(finished, ["test_framework:libtest", event_type]);
        }

        let (created, finished) = container_event_tags("event_type:session", false, false);
        assert!(!created.contains(&"has_codeowner:true"));
        assert!(!finished.contains(&"has_codeowner:true"));
        let (_, finished) = container_event_tags("event_type:session", true, true);
        assert_eq!(
            finished,
            [
                "test_framework:libtest",
                "event_type:session",
                "has_codeowner:true",
                "early_flake_detection_abort_reason:faulty",
            ]
        );
    }

    #[test]
    fn a_suite_takes_the_source_file_of_a_test_that_reports_one() {
        let hello = Hello {
            module: "m".into(),
            crate_name: "c".into(),
            binary: "b".into(),
            rustc_version: "1.88.0".into(),
            library_version: "0.0.0".into(),
            command: "cargo test".into(),
            working_dir: std::env::temp_dir()
                .join(format!("dd-test-session-{:x}", new_id()))
                .to_string_lossy()
                .to_string(),
            parent_pid: None,
        };
        let (url, _) = poisoning_server();
        let config = Config::from_lookup(|key| match key {
            "DD_API_KEY" => Some("k".into()),
            "DD_CIVISIBILITY_AGENTLESS_URL" => Some(url.clone()),
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED" => Some("false".into()),
            _ => None,
        });
        let (mut session, _) = AgentSession::start(&hello, config);
        let record = |source_file: Option<&str>| TestRecord {
            trace_id: 1,
            span_id: 2,
            suite: "s".into(),
            name: "t".into(),
            source_file: source_file.map(str::to_string),
            start_line: 0,
            end_line: 0,
            start: 0,
            duration: 1_000_000,
            tags: BTreeMap::new(),
            error: None,
            outcome: Some(Status::Pass),
        };
        session.record(record(None));
        session.record(record(Some("src/lib.rs")));
        assert_eq!(session.suites["s"].source_file.as_deref(), Some("src/lib.rs"));
        session.finish(Some(Finish::default()));
    }

    #[test]
    fn an_absolute_source_file_lies_outside_the_repository() {
        let codeowners = Codeowners::parse("* @all\n");
        assert!(codeowners_tag(Some(&codeowners), "src/lib.rs").is_some());
        assert_eq!(codeowners_tag(Some(&codeowners), "/elsewhere/src/lib.rs"), None);
    }

    #[test]
    fn event_finished_tags_describe_retries() {
        let tags: BTreeMap<String, String> = [
            ("test.is_retry", "true"),
            ("test.retry_reason", "auto_test_retry"),
            ("test.has_failed_all_retries", "true"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(
            event_finished_tags(&tags),
            [
                "test_framework:libtest",
                "event_type:test",
                "is_retry:true",
                "has_failed_all_retries:true",
                "retry_reason:auto_test_retry",
            ]
        );
        assert_eq!(
            event_finished_tags(&BTreeMap::new()),
            ["test_framework:libtest", "event_type:test"]
        );
    }

    #[test]
    fn features_load_from_the_cache_when_another_agent_found_the_api_unreachable() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.read(&mut [0; 65536]);
                let body = r#"{"data":{"attributes":{"flaky_test_retries_enabled":true}}}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let config = Config::from_lookup(|key| match key {
            "DD_API_KEY" => Some("k".into()),
            "DD_CIVISIBILITY_AGENTLESS_URL" => Some(url.clone()),
            _ => None,
        });
        let dir = std::env::temp_dir().join(format!("dd-test-session-cache-{:x}", new_id()));
        let scope = Scope::select(&Tags::new(), None, Some(1)).unwrap();
        let cache = ReadCache::new(dir.clone(), &scope, &config, "0");
        let context = RequestContext::default();
        let load = |transport: &Transport| load_features(transport, Some(&cache), None, &context, &config, "m");

        let first = Transport::new(&config, Some(cache.clone())).unwrap();
        assert!(load(&first).auto_test_retries.is_some());
        cache.mark_unreachable(&url);
        let next = Transport::new(&config, Some(cache.clone())).unwrap();
        assert!(next.is_unreachable(Intake::Api));
        assert!(load(&next).auto_test_retries.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn derives_repository_names() {
        assert_eq!(
            repository_name("https://github.com/tokio-rs/bytes.git").as_deref(),
            Some("bytes")
        );
        assert_eq!(
            repository_name("git@github.com:DataDog/dd-test-rs").as_deref(),
            Some("dd-test-rs")
        );
    }

    const SETTINGS: &str = r#"{"data":{"attributes":{}}}"#;

    const SETTINGS_PATH: &str = "/api/v2/libraries/tests/services/setting";

    #[derive(Default)]
    struct Requests {
        heads: AtomicUsize,
        settings: AtomicUsize,
        uploads: AtomicUsize,
        upload_bytes: AtomicUsize,
        answered: AtomicUsize,
        poisoned: AtomicUsize,
        unexpected: AtomicUsize,
    }

    fn poisoning_server() -> (String, Arc<Requests>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Requests::default());
        let recorder = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let requests = Arc::clone(&recorder);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    let mut poisoned = false;
                    while let Some((method, path, length)) = read_request(&mut reader) {
                        match (method.as_str(), path.as_str()) {
                            ("HEAD", _) => {
                                requests.heads.fetch_add(1, Ordering::SeqCst);
                                poisoned = true;
                                let _ = reader
                                    .get_mut()
                                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                                continue;
                            }
                            ("POST", "/api/v2/citestcycle") => {
                                requests.uploads.fetch_add(1, Ordering::SeqCst);
                                requests.upload_bytes.fetch_add(length, Ordering::SeqCst);
                            }
                            ("POST", SETTINGS_PATH) => {
                                requests.settings.fetch_add(1, Ordering::SeqCst);
                            }
                            _ => {
                                requests.unexpected.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        if poisoned {
                            requests.poisoned.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(150));
                            return;
                        }
                        requests.answered.fetch_add(1, Ordering::SeqCst);
                        let _ = write!(
                            reader.get_mut(),
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{SETTINGS}",
                            SETTINGS.len()
                        );
                    }
                });
            }
        });
        (url, requests)
    }

    fn read_request(reader: &mut BufReader<TcpStream>) -> Option<(String, String, usize)> {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let mut length = 0;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).ok()? == 0 {
                return None;
            }
            if header.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().ok()?;
                }
            }
        }
        reader.read_exact(&mut vec![0; length]).ok()?;
        Some((method, path, length))
    }

    #[test]
    fn starting_a_session_does_not_poison_the_first_upload() {
        let (url, requests) = poisoning_server();
        let config = Config::from_lookup(|key| match key {
            "DD_API_KEY" => Some("k".into()),
            "DD_CIVISIBILITY_AGENTLESS_URL" => Some(url.clone()),
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED" => Some("false".into()),
            _ => None,
        });
        let hello = Hello {
            module: "m".into(),
            crate_name: "c".into(),
            binary: "b".into(),
            rustc_version: "1.88.0".into(),
            library_version: "0.0.0".into(),
            command: "cargo test".into(),
            working_dir: std::env::temp_dir()
                .join(format!("dd-test-session-{:x}", new_id()))
                .to_string_lossy()
                .to_string(),
            parent_pid: None,
        };
        let (mut session, _) = AgentSession::start(&hello, config);
        std::thread::sleep(Duration::from_millis(200));
        session.record(TestRecord {
            trace_id: 1,
            span_id: 2,
            suite: "s".into(),
            name: "t".into(),
            source_file: None,
            start_line: 0,
            end_line: 0,
            start: 0,
            duration: 1_000_000,
            tags: BTreeMap::new(),
            error: None,
            outcome: Some(Status::Pass),
        });
        session.finish(Some(Finish::default()));
        assert_eq!(requests.heads.load(Ordering::SeqCst), 0);
        assert_eq!(requests.settings.load(Ordering::SeqCst), 1);
        assert_eq!(requests.uploads.load(Ordering::SeqCst), 1);
        assert!(requests.upload_bytes.load(Ordering::SeqCst) > 0);
        assert_eq!(requests.poisoned.load(Ordering::SeqCst), 0);
        assert_eq!(requests.answered.load(Ordering::SeqCst), 2);
        assert_eq!(requests.unexpected.load(Ordering::SeqCst), 0);
    }
}
