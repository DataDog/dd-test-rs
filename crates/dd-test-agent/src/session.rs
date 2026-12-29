// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::api::{self, RequestContext, Settings};
use crate::ci::{self, ProcessEnv, Tags};
use crate::codeowners::Codeowners;
use crate::config::Config;
use crate::event::{encode_payload, Kind, Metadata, Span};
use crate::ids::{new_id, now_nanos};
use crate::nextest;
use crate::read_cache::{self, ReadCache, Scope};
use crate::telemetry::{self, Telemetry};
use crate::transport::{Intake, SharedClient, Transport};
use crate::uploader::Uploader;
use dd_test_core::protocol::{
    AutoTestRetries, Bootstrap, EarlyFlakeDetection, Finish, Hello, RunnerAttempt, Status, TestId, TestManagement,
    TestRecord,
};
use dd_test_core::{debug, warn};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

pub const FRAMEWORK: &str = "libtest";
const DEFAULT_ATTEMPT_TO_FIX_RETRIES: u32 = 20;
const EVENT_TAGS: [&str; 2] = ["test_framework:libtest", "event_type:test"];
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

struct CachedRepo {
    repo_root: PathBuf,
    tags: Tags,
    codeowners: Option<Arc<Codeowners>>,
}

type RepoKey = (Option<PathBuf>, PathBuf);
type TelemetryKey = (String, String, String, String);

/// State shared across test binaries served by one per-invocation agent daemon.
pub struct SharedState {
    config: Config,
    parent_pid: Option<u32>,
    provider_tags: Tags,
    cache: OnceLock<Option<ReadCache>>,
    client: OnceLock<Result<Arc<SharedClient>, String>>,
    repos: Mutex<HashMap<RepoKey, Arc<CachedRepo>>>,
    telemetry: Mutex<HashMap<TelemetryKey, Option<Arc<Telemetry>>>>,
    warned_runtime_tags: AtomicBool,
}

impl SharedState {
    pub fn new(config: Config, parent_pid: Option<u32>) -> SharedState {
        Self::new_with_env(config, parent_pid, &ProcessEnv)
    }

    fn new_with_env(config: Config, parent_pid: Option<u32>, env: &dyn ci::Env) -> SharedState {
        SharedState {
            config,
            parent_pid,
            provider_tags: ci::provider_tags(env),
            cache: OnceLock::new(),
            client: OnceLock::new(),
            repos: Mutex::new(HashMap::new()),
            telemetry: Mutex::new(HashMap::new()),
            warned_runtime_tags: AtomicBool::new(false),
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn cache(&self, library_version: &str) -> Option<ReadCache> {
        self.cache
            .get_or_init(|| {
                let nextest_run_id = std::env::var("NEXTEST_RUN_ID").ok();
                Scope::select(&self.provider_tags, nextest_run_id.as_deref(), self.parent_pid)
                    .map(|scope| ReadCache::new(read_cache::default_dir(), &scope, &self.config, library_version))
            })
            .clone()
    }

    fn transport(&self, library_version: &str) -> Option<Arc<Transport>> {
        match self
            .client
            .get_or_init(|| SharedClient::new(&self.config).map(Arc::new))
        {
            Ok(client) => Some(Arc::new(Transport::with_client(
                Arc::clone(client),
                &self.config,
                self.cache(library_version),
            ))),
            Err(error) => {
                warn!("test results will not be sent to Datadog: {error}");
                None
            }
        }
    }

    fn repo_key(&self, env: &dyn ci::Env, working_dir: &Path) -> RepoKey {
        if env.is_set("GIT_CEILING_DIRECTORIES") || env.is_set("GIT_DIR") || env.is_set("GIT_WORK_TREE") {
            return (None, working_dir.to_path_buf());
        }
        let checkout_root = find_git_root(working_dir);
        let provider_workspace = self.provider_tags.get("ci.workspace_path").map(String::as_str);
        let root_key = match (provider_workspace, &checkout_root) {
            (Some(workspace), _) => repo_root(Some(workspace), working_dir),
            (None, Some(git_root)) => git_root.clone(),
            (None, None) => working_dir.to_path_buf(),
        };
        (checkout_root, root_key)
    }

    fn repo_for(&self, working_dir: &Path, cache: Option<&ReadCache>) -> Arc<CachedRepo> {
        self.repo_for_with_env(&ProcessEnv, working_dir, cache)
    }

    fn repo_for_with_env(&self, env: &dyn ci::Env, working_dir: &Path, cache: Option<&ReadCache>) -> Arc<CachedRepo> {
        let key = self.repo_key(env, working_dir);
        {
            let repos = self.repos.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(found) = repos.get(&key) {
                return Arc::clone(found);
            }
        }
        let tags = ci::collect(env, self.provider_tags.clone(), working_dir, cache);
        let root = repo_root(tags.get("ci.workspace_path").map(String::as_str), working_dir);
        let codeowners = Codeowners::discover(&root).map(Arc::new);
        let entry = Arc::new(CachedRepo {
            repo_root: root,
            tags,
            codeowners,
        });
        let mut repos = self.repos.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(repos.entry(key).or_insert(entry))
    }

    fn telemetry(
        &self,
        service: &str,
        env: &str,
        rustc_version: &str,
        library_version: &str,
    ) -> Option<Arc<Telemetry>> {
        let key = (
            service.to_string(),
            env.to_string(),
            rustc_version.to_string(),
            library_version.to_string(),
        );
        let mut map = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&key) {
            return existing.clone();
        }
        let started = Telemetry::start(&self.config, service, env, rustc_version, library_version).map(Arc::new);
        map.insert(key, started.clone());
        started
    }

    /// Flushes and stops every telemetry worker started by this daemon.
    pub fn shutdown(&self) {
        let entries: Vec<Arc<Telemetry>> = {
            let mut map = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().filter_map(|(_, t)| t).collect()
        };
        for telemetry in entries {
            telemetry.stop();
        }
    }
}

fn find_git_root(working_dir: &Path) -> Option<PathBuf> {
    let mut current = working_dir;
    loop {
        if current.join(".git").exists() {
            return Some(current.to_path_buf());
        }
        current = current.parent()?;
    }
}

/// Resolves the shared run `service` for a `cargo nextest run` from the
/// workspace root separately from the package's own Git metadata. That keeps
/// every package in the workspace on one `service` (even across submodules or
/// workspaces without a root Git remote) while preserving a nested package's
/// `git.repository_url` for Test Management and other feature requests.
fn resolve_nextest_service(
    hello: &Hello,
    config: &Config,
    working_dir: &Path,
    package_tags: &Tags,
    workspace_repo_service: impl FnOnce(&Path) -> Option<String>,
) -> Option<String> {
    if config.service.is_some() {
        return None;
    }
    let ws_root = nextest::workspace_root(hello)?;
    let same_repo = ws_root == working_dir
        || (!ci::Env::is_set(&ProcessEnv, "GIT_CEILING_DIRECTORIES")
            && !ci::Env::is_set(&ProcessEnv, "GIT_DIR")
            && !ci::Env::is_set(&ProcessEnv, "GIT_WORK_TREE")
            && find_git_root(working_dir) == find_git_root(&ws_root));
    let git_service = if same_repo {
        package_tags
            .get("git.repository_url")
            .and_then(|url| repository_name(url))
    } else {
        workspace_repo_service(&ws_root)
    };
    git_service.or_else(|| nextest::workspace_service(hello))
}

/// One test session: one test binary, or the run of a `cargo nextest run`.
pub struct AgentSession {
    cache: Option<ReadCache>,
    uploader: Uploader,
    telemetry: Option<Arc<Telemetry>>,
    owns_telemetry: bool,
    provider: String,
    service: String,
    module: String,
    command: String,
    working_directory: String,
    repo_root: PathBuf,
    codeowners: Option<Arc<Codeowners>>,
    codeowners_cache: HashMap<String, Option<String>>,
    metadata: Metadata,
    common: Arc<Tags>,
    session_id: u64,
    module_id: u64,
    start: i64,
    early_flake_detection: bool,
    test_management: bool,
    suites: BTreeMap<String, SuiteState>,
    counts: Counts,
    /// The test scheduled by `cargo nextest` when runner retries are enabled
    /// and another attempt can still run (`attempt.number < attempt.total`).
    /// Its outcome is persisted independently of whether Attempt to Fix was
    /// active on this attempt so a passing attempt 1 is preserved if Test
    /// Management was temporarily unavailable and recovers on attempt 2.
    scheduled_retryable_test: Option<TestId>,
    scheduled_test_passed: bool,
    /// Whether the scheduled test is running under Attempt to Fix on this
    /// attempt, scoping prior-attempt lookups on retries to ATF tests.
    scheduled_attempt_to_fix: bool,
    run: Option<nextest::Member>,
    finalizer: Cell<Option<nextest::Finalizer>>,
}

impl AgentSession {
    pub fn start(hello: &Hello, config: Config) -> (AgentSession, Bootstrap) {
        if let Some(warning) = &config.runtime_tags_warning {
            warn!("{warning}");
        }
        let working_dir = canonical(Path::new(&hello.working_dir));
        let provider_tags = ci::provider_tags(&ProcessEnv);
        let nextest_run_id = std::env::var("NEXTEST_RUN_ID").ok();
        let cache = Scope::select(&provider_tags, nextest_run_id.as_deref(), hello.parent_pid)
            .map(|scope| ReadCache::new(read_cache::default_dir(), &scope, &config, &hello.library_version));
        let tags = ci::collect(&ProcessEnv, provider_tags.clone(), &working_dir, cache.as_ref());
        let workspace_service = resolve_nextest_service(hello, &config, &working_dir, &tags, |ws_root| {
            ci::collect(&ProcessEnv, provider_tags.clone(), ws_root, cache.as_ref())
                .get("git.repository_url")
                .and_then(|url| repository_name(url))
        });
        let repo_root = repo_root(tags.get("ci.workspace_path").map(String::as_str), &working_dir);
        let codeowners = Codeowners::discover(&repo_root).map(Arc::new);
        let transport = match Transport::new(&config, cache.clone()) {
            Ok(transport) => Some(Arc::new(transport)),
            Err(error) => {
                warn!("test results will not be sent to Datadog: {error}");
                None
            }
        };
        Self::build(
            hello,
            &config,
            &working_dir,
            cache.as_ref(),
            &tags,
            workspace_service,
            repo_root,
            codeowners,
            transport,
            |service, env| {
                Telemetry::start(&config, service, env, &hello.rustc_version, &hello.library_version).map(Arc::new)
            },
            true,
        )
    }

    /// Starts a session reusing the daemon's shared transport, telemetry, and
    /// cached git/CODEOWNERS discovery.
    pub fn start_shared(hello: &Hello, shared: &SharedState) -> (AgentSession, Bootstrap) {
        if let Some(warning) = &shared.config.runtime_tags_warning {
            if !shared.warned_runtime_tags.swap(true, Ordering::AcqRel) {
                warn!("{warning}");
            }
        }
        let working_dir = canonical(Path::new(&hello.working_dir));
        let cache = shared.cache(&hello.library_version);
        let repo = shared.repo_for(&working_dir, cache.as_ref());
        let workspace_service = resolve_nextest_service(hello, &shared.config, &working_dir, &repo.tags, |ws_root| {
            shared
                .repo_for(ws_root, cache.as_ref())
                .tags
                .get("git.repository_url")
                .and_then(|url| repository_name(url))
        });
        let transport = shared.transport(&hello.library_version);
        Self::build(
            hello,
            &shared.config,
            &working_dir,
            cache.as_ref(),
            &repo.tags,
            workspace_service,
            repo.repo_root.clone(),
            repo.codeowners.clone(),
            transport,
            |service, env| shared.telemetry(service, env, &hello.rustc_version, &hello.library_version),
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        hello: &Hello,
        config: &Config,
        working_dir: &Path,
        cache: Option<&ReadCache>,
        tags: &Tags,
        workspace_service: Option<String>,
        repo_root: PathBuf,
        codeowners: Option<Arc<Codeowners>>,
        transport: Option<Arc<Transport>>,
        telemetry_fn: impl FnOnce(&str, &str) -> Option<Arc<Telemetry>>,
        owns_telemetry: bool,
    ) -> (AgentSession, Bootstrap) {
        let user_service = config.service.clone();
        let service = user_service
            .clone()
            .or(workspace_service)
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
        for (key, value) in &config.runtime_tags {
            configurations.insert(key.clone(), value.clone());
        }

        let mut common = config.tags.clone();
        common.extend(tags.clone());
        common.extend(configurations.clone());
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
        let telemetry = telemetry_fn(&service, &env);
        let LoadedFeatures {
            mut bootstrap,
            test_management_failed,
        } = load_features(
            transport.as_deref(),
            cache,
            telemetry.as_deref(),
            &context,
            config,
            &hello.module,
        );
        bootstrap.repo_root = Some(repo_root.to_string_lossy().to_string());
        bootstrap.runner_attempt = nextest::runner_attempt(hello);

        let working_directory = relative_directory(&repo_root, working_dir);
        let metadata = Metadata {
            runtime_id: format!("{:016x}{:016x}", new_id(), new_id()),
            library_version: hello.library_version.clone(),
            env,
            session_name: session_name(config.session_name.as_deref(), tags, &hello.command),
        };
        let uploader = Uploader::start(metadata.clone(), {
            let telemetry = telemetry.clone();
            let metadata = metadata.clone();
            move |spans| {
                upload(transport.as_deref(), telemetry.as_deref(), &metadata, &spans);
            }
        });
        let scheduled_attempt_to_fix = bootstrap.runner_attempt.as_ref().is_some_and(|attempt| {
            bootstrap
                .test_management
                .as_ref()
                .and_then(|tm| tm.tests.get(&attempt.test))
                .is_some_and(|props| props.attempt_to_fix)
        });
        // Persist scheduled test outcomes only when another nextest attempt can
        // still run and either Attempt to Fix is active for this test or Test
        // Management was eligible (enabled with a repository URL) and failed to
        // load on this attempt (so a passing attempt 1 is preserved if Test
        // Management recovers on a retry). Ineligible, disabled, or normal
        // non-ATF tests incur zero extra disk I/O.
        let scheduled_retryable_test = bootstrap
            .runner_attempt
            .as_ref()
            .filter(|attempt| attempt.number < attempt.total && (scheduled_attempt_to_fix || test_management_failed))
            .map(|attempt| attempt.test.clone());
        let session = AgentSession {
            cache: cache.cloned(),
            uploader,
            telemetry,
            owns_telemetry,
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
            common: Arc::new(common),
            session_id: new_id(),
            module_id: new_id(),
            start: now_nanos(),
            early_flake_detection: bootstrap.early_flake_detection.is_some(),
            test_management: bootstrap.test_management.is_some(),
            suites: BTreeMap::new(),
            counts: Counts::default(),
            scheduled_retryable_test,
            scheduled_test_passed: false,
            scheduled_attempt_to_fix,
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
            common: (*self.common).clone(),
        };
        let Some(run) = nextest::join(
            hello,
            &self.module,
            &self.repo_root,
            &self.metadata.runtime_id,
            self.start,
            self.cache.clone(),
            context,
        ) else {
            return;
        };
        self.service = run.service().to_string();
        self.working_directory = run.working_directory().to_string();
        self.session_id = run.session_id();
        self.module_id = run.module_id();
        self.run = Some(run);
    }

    pub fn is_shared_run(&self) -> bool {
        self.run.is_some()
    }

    pub fn resolve_runner_attempt(&self, attempt: &mut RunnerAttempt) {
        if attempt.number <= 1 || !self.scheduled_attempt_to_fix {
            attempt.prior_failure = false;
            return;
        }
        attempt.prior_failure = match &self.run {
            Some(run) => run.has_atf_failure(&attempt.test.0, &attempt.test.1).unwrap_or(false),
            None => false,
        };
    }

    pub fn efd_check(&self, tests: &[(TestId, bool)], threshold: f64) -> Option<bool> {
        self.run.as_ref()?.efd_check(tests, threshold)
    }

    pub fn atr_admit(&self, test: &TestId, budget: u32) -> Option<bool> {
        self.run.as_ref()?.atr_admit(test, budget)
    }

    /// The `test.codeowners` tag of the file a test lives in, looked up once per file.
    fn codeowners_for(&mut self, source_file: &str) -> Option<String> {
        if let Some(tag) = self.codeowners_cache.get(source_file) {
            return tag.clone();
        }
        let tag = codeowners_tag(self.codeowners.as_deref(), source_file);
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
        span.set_common(Arc::clone(&self.common));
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
        let is_scheduled_retryable = self
            .scheduled_retryable_test
            .as_ref()
            .is_some_and(|(s, n)| s == &record.suite && n == &record.name);
        if is_scheduled_retryable {
            if record.outcome == Some(Status::Fail) {
                if let Some(run) = &self.run {
                    run.record_atf_failure(&record.suite, &record.name);
                }
            } else if record.outcome == Some(Status::Pass) {
                self.scheduled_test_passed = true;
                if let Some(run) = &self.run {
                    run.record_atf_pass(&record.suite, &record.name);
                }
            }
        }
        span.extend_meta(record.tags);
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
            if finish.is_none() && !self.scheduled_test_passed {
                if let Some((suite, name)) = &self.scheduled_retryable_test {
                    run.record_atf_failure(suite, name);
                }
            }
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
            span.duration = suite.end - suite.start;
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
            span.duration = end - self.start;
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
            if self.owns_telemetry {
                t.stop();
            } else {
                t.flush();
            }
        }
        if let Some(finalizer) = self.finalizer.take() {
            finalizer.run();
        }
    }

    fn container(&self, kind: Kind, name: &str, resource: &str) -> Span {
        let mut span = Span::new(kind, name, resource, &self.service, self.start);
        span.session_id = self.session_id;
        span.module_id = self.module_id;
        span.set_common(Arc::clone(&self.common));
        span.remove("span.kind");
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
            let mut tags = telemetry::error_tags(error);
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

pub(crate) fn set_status(span: &mut Span, status: Status) {
    span.set("test.status", status.as_str());
    span.error = status == Status::Fail;
}

struct LoadedFeatures {
    bootstrap: Bootstrap,
    test_management_failed: bool,
}

fn load_features(
    transport: Option<&Transport>,
    cache: Option<&ReadCache>,
    telemetry: Option<&Telemetry>,
    context: &RequestContext,
    config: &Config,
    module: &str,
) -> LoadedFeatures {
    let tm_eligible = config.test_management_enabled && !context.repository_url.is_empty();
    let Some(transport) = transport else {
        return LoadedFeatures {
            bootstrap: Bootstrap::default(),
            test_management_failed: tm_eligible,
        };
    };
    let (settings, settings_failed) = match api::fetch_settings(transport, cache, context, telemetry) {
        Ok(settings) => (settings, false),
        Err(error) => {
            warn!("could not fetch Test Optimization settings, features are disabled: {error}");
            (Settings::default(), true)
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
    let want_tm = settings.test_management.enabled && tm_eligible;

    let warn_sink = dd_test_core::log::current_warn_sink();
    let (known, properties) = std::thread::scope(|scope| {
        let known = want_efd.then(|| {
            let sink = warn_sink.clone();
            scope.spawn(move || {
                dd_test_core::log::with_warn_sink(sink, || api::fetch_known_tests(transport, cache, context, telemetry))
            })
        });
        let properties = want_tm.then(|| {
            let sink = warn_sink.clone();
            scope.spawn(move || {
                dd_test_core::log::with_warn_sink(sink, || {
                    api::fetch_test_management(transport, cache, context, telemetry)
                })
            })
        });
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
    let mut test_management_failed = tm_eligible && settings_failed;
    let test_management = match properties {
        Some(Ok(response)) if response.total_tests > 0 => Some(TestManagement {
            attempt_to_fix_retries: config
                .attempt_to_fix_retries
                .or(settings.test_management.attempt_to_fix_retries)
                .unwrap_or(DEFAULT_ATTEMPT_TO_FIX_RETRIES),
            tests: response
                .properties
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
            test_management_failed = true;
            None
        }
        None => None,
    };
    LoadedFeatures {
        bootstrap: Bootstrap {
            repo_root: None,
            runner_attempt: None,
            shared_session: false,
            auto_test_retries,
            early_flake_detection,
            test_management,
        },
        test_management_failed,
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
        let load = |transport: &Transport| {
            load_features(Some(transport), Some(&cache), None, &context, &config, "m").bootstrap
        };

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

    #[test]
    fn shared_state_distinguishes_git_checkouts_in_same_ci_workspace() {
        use std::process::Command;

        struct MapEnv(BTreeMap<String, String>);
        impl ci::Env for MapEnv {
            fn get(&self, key: &str) -> Option<String> {
                self.0.get(key).cloned()
            }
            fn vars(&self) -> Vec<(String, String)> {
                self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            }
        }

        let dir = std::env::temp_dir().join(format!("dd-test-multi-git-{:x}", new_id()));
        let repo_a = dir.join("repo-a");
        let repo_b = dir.join("repo-b");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();

        let init_repo = |path: &Path, remote: &str, msg: &str| {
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
            std::fs::write(path.join("file.txt"), msg).unwrap();
            run(&["add", "file.txt"]);
            run(&["commit", "-q", "--no-gpg-sign", "-m", msg]);
        };

        init_repo(&repo_a, "https://github.com/example/repo-a.git", "commit-a");
        init_repo(&repo_b, "https://github.com/example/repo-b.git", "commit-b");

        let workspace = canonical(&dir);
        let env = MapEnv(BTreeMap::from([
            ("JENKINS_URL".to_string(), "https://jenkins.example.com".to_string()),
            ("WORKSPACE".to_string(), workspace.to_string_lossy().to_string()),
        ]));
        let config = Config::from_lookup(|_| None);
        let shared = SharedState::new_with_env(config, Some(std::process::id()), &env);

        let cached_a = shared.repo_for_with_env(&env, &canonical(&repo_a), None);
        let cached_b = shared.repo_for_with_env(&env, &canonical(&repo_b), None);

        assert_eq!(cached_a.repo_root, workspace);
        assert_eq!(cached_b.repo_root, workspace);
        assert_eq!(
            cached_a.tags.get("git.repository_url").map(String::as_str),
            Some("https://github.com/example/repo-a.git")
        );
        assert_eq!(
            cached_b.tags.get("git.repository_url").map(String::as_str),
            Some("https://github.com/example/repo-b.git")
        );
        assert_ne!(cached_a.tags.get("git.commit.sha"), cached_b.tags.get("git.commit.sha"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_state_keys_by_working_dir_when_git_ceiling_is_set() {
        struct MapEnv(BTreeMap<String, String>);
        impl ci::Env for MapEnv {
            fn get(&self, key: &str) -> Option<String> {
                self.0.get(key).cloned()
            }
            fn vars(&self) -> Vec<(String, String)> {
                self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            }
        }

        let dir = std::env::temp_dir().join(format!("dd-test-git-ceiling-{:x}", new_id()));
        let pkg_a = dir.join("pkg-a");
        let pkg_b = dir.join("pkg-b");
        std::fs::create_dir_all(&dir).unwrap();
        // An invalid gitfile preserves the cache-key marker while stopping Git
        // from walking past the fixture into an enclosing checkout.
        std::fs::write(dir.join(".git"), "gitdir: missing\n").unwrap();
        std::fs::create_dir_all(&pkg_a).unwrap();
        std::fs::create_dir_all(&pkg_b).unwrap();
        std::fs::write(pkg_a.join("CODEOWNERS"), "* @team-a\n").unwrap();
        std::fs::write(pkg_b.join("CODEOWNERS"), "* @team-b\n").unwrap();

        let pkg_a = canonical(&pkg_a);
        let pkg_b = canonical(&pkg_b);
        let empty_env = MapEnv(BTreeMap::new());
        let ceiling_env = MapEnv(BTreeMap::from([(
            "GIT_CEILING_DIRECTORIES".to_string(),
            canonical(&dir).to_string_lossy().to_string(),
        )]));

        let config = Config::from_lookup(|_| None);
        let shared = SharedState::new_with_env(config, Some(std::process::id()), &ceiling_env);

        assert_eq!(shared.repo_key(&empty_env, &pkg_a), shared.repo_key(&empty_env, &pkg_b));
        assert_eq!(shared.repo_key(&ceiling_env, &pkg_a), (None, pkg_a.clone()));
        assert_eq!(shared.repo_key(&ceiling_env, &pkg_b), (None, pkg_b.clone()));

        let cached_a = shared.repo_for_with_env(&ceiling_env, &pkg_a, None);
        let cached_b = shared.repo_for_with_env(&ceiling_env, &pkg_b, None);

        assert_eq!(cached_a.repo_root, pkg_a);
        assert_eq!(cached_b.repo_root, pkg_b);
        assert_eq!(
            cached_a.codeowners.as_deref().map(|c| c.owners("src/lib.rs")),
            Some(vec!["@team-a"])
        );
        assert_eq!(
            cached_b.codeowners.as_deref().map(|c| c.owners("src/lib.rs")),
            Some(vec!["@team-b"])
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_state_keys_by_working_dir_when_git_work_tree_is_set() {
        struct MapEnv(BTreeMap<String, String>);
        impl ci::Env for MapEnv {
            fn get(&self, key: &str) -> Option<String> {
                self.0.get(key).cloned()
            }
            fn vars(&self) -> Vec<(String, String)> {
                self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            }
        }

        let dir = std::env::temp_dir().join(format!("dd-test-git-work-tree-{:x}", new_id()));
        let pkg_a = dir.join("pkg-a");
        let pkg_b = dir.join("pkg-b");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".git"), "gitdir: missing\n").unwrap();
        std::fs::create_dir_all(&pkg_a).unwrap();
        std::fs::create_dir_all(&pkg_b).unwrap();
        std::fs::write(pkg_a.join("CODEOWNERS"), "* @team-a\n").unwrap();
        std::fs::write(pkg_b.join("CODEOWNERS"), "* @team-b\n").unwrap();

        let pkg_a = canonical(&pkg_a);
        let pkg_b = canonical(&pkg_b);
        let empty_env = MapEnv(BTreeMap::new());
        let work_tree_env = MapEnv(BTreeMap::from([("GIT_WORK_TREE".to_string(), ".".to_string())]));

        let config = Config::from_lookup(|_| None);
        let shared = SharedState::new_with_env(config, Some(std::process::id()), &work_tree_env);

        assert_eq!(shared.repo_key(&empty_env, &pkg_a), shared.repo_key(&empty_env, &pkg_b));
        assert_eq!(shared.repo_key(&work_tree_env, &pkg_a), (None, pkg_a.clone()));
        assert_eq!(shared.repo_key(&work_tree_env, &pkg_b), (None, pkg_b.clone()));

        let cached_a = shared.repo_for_with_env(&work_tree_env, &pkg_a, None);
        let cached_b = shared.repo_for_with_env(&work_tree_env, &pkg_b, None);

        assert_eq!(cached_a.repo_root, pkg_a);
        assert_eq!(cached_b.repo_root, pkg_b);
        assert_eq!(
            cached_a.codeowners.as_deref().map(|c| c.owners("src/lib.rs")),
            Some(vec!["@team-a"])
        );
        assert_eq!(
            cached_b.codeowners.as_deref().map(|c| c.owners("src/lib.rs")),
            Some(vec!["@team-b"])
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_state_keys_by_working_dir_when_git_dir_is_set() {
        struct MapEnv(BTreeMap<String, String>);
        impl ci::Env for MapEnv {
            fn get(&self, key: &str) -> Option<String> {
                self.0.get(key).cloned()
            }
            fn vars(&self) -> Vec<(String, String)> {
                self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            }
        }

        let dir = std::env::temp_dir().join(format!("dd-test-git-dir-{:x}", new_id()));
        let pkg_a = dir.join("pkg-a");
        let pkg_b = dir.join("pkg-b");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".git"), "gitdir: missing\n").unwrap();
        std::fs::create_dir_all(&pkg_a).unwrap();
        std::fs::create_dir_all(&pkg_b).unwrap();
        std::fs::write(pkg_a.join("CODEOWNERS"), "* @team-a\n").unwrap();
        std::fs::write(pkg_b.join("CODEOWNERS"), "* @team-b\n").unwrap();

        let pkg_a = canonical(&pkg_a);
        let pkg_b = canonical(&pkg_b);
        let empty_env = MapEnv(BTreeMap::new());
        let git_dir_env = MapEnv(BTreeMap::from([("GIT_DIR".to_string(), "../.git".to_string())]));

        let config = Config::from_lookup(|_| None);
        let shared = SharedState::new_with_env(config, Some(std::process::id()), &git_dir_env);

        assert_eq!(shared.repo_key(&empty_env, &pkg_a), shared.repo_key(&empty_env, &pkg_b));
        assert_eq!(shared.repo_key(&git_dir_env, &pkg_a), (None, pkg_a.clone()));
        assert_eq!(shared.repo_key(&git_dir_env, &pkg_b), (None, pkg_b.clone()));

        let cached_a = shared.repo_for_with_env(&git_dir_env, &pkg_a, None);
        let cached_b = shared.repo_for_with_env(&git_dir_env, &pkg_b, None);

        assert_eq!(cached_a.repo_root, pkg_a);
        assert_eq!(cached_b.repo_root, pkg_b);
        assert_eq!(
            cached_a.codeowners.as_deref().map(|c| c.owners("src/lib.rs")),
            Some(vec!["@team-a"])
        );
        assert_eq!(
            cached_b.codeowners.as_deref().map(|c| c.owners("src/lib.rs")),
            Some(vec!["@team-b"])
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_features_distinguishes_test_management_failure_from_ineligible_or_disabled() {
        let serve_once = |settings_resp: &'static str, tm_resp: &'static str| -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                    let mut length = 0usize;
                    loop {
                        let mut h = String::new();
                        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; length];
                    let _ = reader.read_exact(&mut body);
                    let mut stream = reader.into_inner();
                    let reply = if path == SETTINGS_PATH { settings_resp } else { tm_resp };
                    let _ = stream.write_all(reply.as_bytes());
                }
            });
            url
        };

        let ok_json = |body: &str| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let bad_req = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

        let make_config = |url: &str, tm_enabled: bool| {
            let url = url.to_string();
            let tm_flag = if tm_enabled { "true" } else { "false" }.to_string();
            Config::from_lookup(|key| match key {
                "DD_API_KEY" => Some("k".into()),
                "DD_CIVISIBILITY_AGENTLESS_URL" => Some(url.clone()),
                "DD_TEST_MANAGEMENT_ENABLED" => Some(tm_flag.clone()),
                _ => None,
            })
        };

        let with_repo = RequestContext {
            repository_url: "https://example.com/repo.git".into(),
            ..RequestContext::default()
        };
        let no_repo = RequestContext::default();

        // 1. Ineligible (no repository URL): even if settings fail, TM is not eligible.
        let url_err = serve_once(bad_req, bad_req);
        let cfg = make_config(&url_err, true);
        let t = Transport::new(&cfg, None).unwrap();
        assert!(!load_features(Some(&t), None, None, &no_repo, &cfg, "m").test_management_failed);

        // 2. Eligible + settings failure -> test_management_failed == true.
        assert!(load_features(Some(&t), None, None, &with_repo, &cfg, "m").test_management_failed);

        // 3. Disabled in local config -> test_management_failed == false.
        let cfg_off = make_config(&url_err, false);
        let t_off = Transport::new(&cfg_off, None).unwrap();
        assert!(!load_features(Some(&t_off), None, None, &with_repo, &cfg_off, "m").test_management_failed);

        // 4. Disabled in backend settings -> test_management_failed == false.
        let settings_off =
            Box::leak(ok_json(r#"{"data":{"attributes":{"test_management":{"enabled":false}}}}"#).into_boxed_str());
        let url_disabled = serve_once(settings_off, bad_req);
        let cfg_dis = make_config(&url_disabled, true);
        let t_dis = Transport::new(&cfg_dis, None).unwrap();
        assert!(!load_features(Some(&t_dis), None, None, &with_repo, &cfg_dis, "m").test_management_failed);

        // 5. Eligible + enabled in settings + TM endpoint fails -> test_management_failed == true.
        let settings_on =
            Box::leak(ok_json(r#"{"data":{"attributes":{"test_management":{"enabled":true}}}}"#).into_boxed_str());
        let url_tm_err = serve_once(settings_on, bad_req);
        let cfg_tm_err = make_config(&url_tm_err, true);
        let t_tm_err = Transport::new(&cfg_tm_err, None).unwrap();
        assert!(load_features(Some(&t_tm_err), None, None, &with_repo, &cfg_tm_err, "m").test_management_failed);

        // 6. Eligible + enabled in settings + TM endpoint succeeds empty -> test_management_failed == false.
        let tm_empty = Box::leak(ok_json(r#"{"data":{"attributes":{"modules":{}}}}"#).into_boxed_str());
        let url_tm_empty = serve_once(settings_on, tm_empty);
        let cfg_tm_empty = make_config(&url_tm_empty, true);
        let t_tm_empty = Transport::new(&cfg_tm_empty, None).unwrap();
        let loaded = load_features(Some(&t_tm_empty), None, None, &with_repo, &cfg_tm_empty, "m");
        assert!(loaded.bootstrap.test_management.is_none());
        assert!(!loaded.test_management_failed);

        // 7. Transport startup failure (transport = None): eligible -> true, ineligible/disabled -> false.
        let loaded_none_eligible = load_features(None, None, None, &with_repo, &cfg, "m");
        assert!(loaded_none_eligible.bootstrap.test_management.is_none());
        assert!(loaded_none_eligible.test_management_failed);
        assert!(!load_features(None, None, None, &no_repo, &cfg, "m").test_management_failed);
        assert!(!load_features(None, None, None, &with_repo, &cfg_off, "m").test_management_failed);
    }

    #[test]
    fn resolve_runner_attempt_uses_current_attempt_when_shared_run_unavailable() {
        let hello = Hello {
            module: "m".into(),
            crate_name: "c".into(),
            binary: "b".into(),
            rustc_version: "1.88.0".into(),
            library_version: "0.0.0".into(),
            command: "cargo test".into(),
            working_dir: std::env::temp_dir()
                .join(format!("dd-test-session-atf-{:x}", new_id()))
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
        session.scheduled_attempt_to_fix = true;
        assert!(session.run.is_none());

        let mut attempt = RunnerAttempt {
            number: 2,
            total: 2,
            test: ("s".into(), "t".into()),
            prior_failure: true,
        };
        session.resolve_runner_attempt(&mut attempt);
        assert!(
            !attempt.prior_failure,
            "missing shared run coordination must fall back to the current attempt result"
        );
        session.finish(Some(Finish::default()));
    }

    #[test]
    fn runtime_tags_override_common_tags_precede_dd_tags_and_warn_once_in_shared_state() {
        let hello = Hello {
            module: "m".into(),
            crate_name: "c".into(),
            binary: "b".into(),
            rustc_version: "1.88.0".into(),
            library_version: "0.0.0".into(),
            command: "cargo test".into(),
            working_dir: std::env::temp_dir()
                .join(format!("dd-test-session-rt-{:x}", new_id()))
                .to_string_lossy()
                .to_string(),
            parent_pid: None,
        };
        let (url, _) = poisoning_server();
        let config = Config::from_lookup(|key| match key {
            "DD_API_KEY" => Some("k".into()),
            "DD_CIVISIBILITY_AGENTLESS_URL" => Some(url.clone()),
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED" => Some("false".into()),
            "DD_TAGS" => Some("os.version:from-dd-tags,runtime.version:from-dd-tags,team:ci".into()),
            "DD_TEST_OPTIMIZATION_RUNTIME_TAGS" => {
                Some(r#"{"os.version":"6.12.0","runtime.name":"custom-rustc","runtime.vendor":"ignored"}"#.into())
            }
            _ => None,
        });
        let (mut session, _) = AgentSession::start(&hello, config);
        assert_eq!(session.common.get("os.version").map(String::as_str), Some("6.12.0"));
        assert_eq!(
            session.common.get("runtime.name").map(String::as_str),
            Some("custom-rustc")
        );
        // Unspecified keys keep their auto-detected values (and still take precedence over DD_TAGS).
        assert_eq!(
            session.common.get("os.platform").map(String::as_str),
            Some(os_platform())
        );
        assert_eq!(
            session.common.get("os.architecture").map(String::as_str),
            Some(std::env::consts::ARCH)
        );
        assert_eq!(
            session.common.get("runtime.version").map(String::as_str),
            Some("1.88.0")
        );
        assert_eq!(
            session.common.get("test.framework_version").map(String::as_str),
            Some("1.88.0")
        );
        assert_eq!(session.common.get("team").map(String::as_str), Some("ci"));
        assert!(!session.common.contains_key("runtime.vendor"));
        session.finish(Some(Finish::default()));

        // Malformed DD_TEST_OPTIMIZATION_RUNTIME_TAGS warns once per SharedState via warn_sink.
        let bad_config = Config::from_lookup(|key| match key {
            "DD_API_KEY" => Some("k".into()),
            "DD_CIVISIBILITY_AGENTLESS_URL" => Some(url.clone()),
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED" => Some("false".into()),
            "DD_TEST_OPTIMIZATION_RUNTIME_TAGS" => Some("{invalid".into()),
            _ => None,
        });
        let shared = SharedState::new(bad_config, None);
        let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink_warnings = Arc::clone(&warnings);
        let sink: dd_test_core::log::WarnSink = Arc::new(move |msg: &str| {
            sink_warnings.lock().unwrap().push(msg.to_string());
        });
        dd_test_core::log::with_warn_sink(Some(sink), || {
            let (mut s1, _) = AgentSession::start_shared(&hello, &shared);
            let (mut s2, _) = AgentSession::start_shared(&hello, &shared);
            assert_eq!(s1.common.get("runtime.name").map(String::as_str), Some("rustc"));
            s1.finish(Some(Finish::default()));
            s2.finish(Some(Finish::default()));
        });
        let rt_warnings: Vec<_> = warnings
            .lock()
            .unwrap()
            .iter()
            .filter(|w| w.contains("DD_TEST_OPTIMIZATION_RUNTIME_TAGS"))
            .cloned()
            .collect();
        assert_eq!(rt_warnings.len(), 1, "expected exactly one warning: {rt_warnings:?}");
    }
}
