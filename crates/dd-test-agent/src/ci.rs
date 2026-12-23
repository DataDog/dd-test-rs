// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::read_cache::ReadCache;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

pub type Tags = BTreeMap<String, String>;

pub trait Env {
    fn get(&self, key: &str) -> Option<String>;
    fn vars(&self) -> Vec<(String, String)>;

    fn is_set(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
}

pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn vars(&self) -> Vec<(String, String)> {
        std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect()
    }

    fn is_set(&self, key: &str) -> bool {
        std::env::var_os(key).is_some()
    }
}

struct Reader<'a>(&'a dyn Env);

impl Reader<'_> {
    fn get(&self, key: &str) -> String {
        self.0.get(key).unwrap_or_default()
    }

    fn first(&self, keys: &[&str]) -> String {
        keys.iter()
            .map(|k| self.get(k))
            .find(|v| !v.is_empty())
            .unwrap_or_default()
    }

    fn env_json(&self, keys: &[&str]) -> String {
        let map: BTreeMap<&str, String> = keys
            .iter()
            .filter_map(|k| {
                let v = self.get(k);
                (!v.is_empty()).then_some((*k, v))
            })
            .collect();
        serde_json::to_string(&map).unwrap_or_default()
    }
}

type Extractor = fn(&Reader<'_>, &mut Tags);

const PROVIDERS: &[(&str, Extractor)] = &[
    ("APPVEYOR", appveyor),
    ("TF_BUILD", azure_pipelines),
    ("BITBUCKET_COMMIT", bitbucket),
    ("BUDDY", buddy),
    ("BUILDKITE", buildkite),
    ("CIRCLECI", circleci),
    ("GITHUB_SHA", github_actions),
    ("GITLAB_CI", gitlab),
    ("JENKINS_URL", jenkins),
    ("TEAMCITY_VERSION", teamcity),
    ("TRAVIS", travis),
    ("BITRISE_BUILD_SLUG", bitrise),
    ("CF_BUILD_ID", codefresh),
    ("CODEBUILD_INITIATOR", aws_codepipeline),
    ("DRONE", drone),
];

const USER_SUPPLIED: &[(&str, &str)] = &[
    ("git.branch", "DD_GIT_BRANCH"),
    ("git.tag", "DD_GIT_TAG"),
    ("git.repository_url", "DD_GIT_REPOSITORY_URL"),
    ("git.commit.sha", "DD_GIT_COMMIT_SHA"),
    ("git.commit.message", "DD_GIT_COMMIT_MESSAGE"),
    ("git.commit.author.name", "DD_GIT_COMMIT_AUTHOR_NAME"),
    ("git.commit.author.email", "DD_GIT_COMMIT_AUTHOR_EMAIL"),
    ("git.commit.author.date", "DD_GIT_COMMIT_AUTHOR_DATE"),
    ("git.commit.committer.name", "DD_GIT_COMMIT_COMMITTER_NAME"),
    ("git.commit.committer.email", "DD_GIT_COMMIT_COMMITTER_EMAIL"),
    ("git.commit.committer.date", "DD_GIT_COMMIT_COMMITTER_DATE"),
    ("git.pull_request.base_branch", "DD_GIT_PULL_REQUEST_BASE_BRANCH"),
    (
        "git.pull_request.base_branch_sha",
        "DD_GIT_PULL_REQUEST_BASE_BRANCH_SHA",
    ),
    ("git.commit.head.sha", "DD_GIT_COMMIT_HEAD_SHA"),
];

/// CI provider tags with user-supplied git overrides, normalized.
pub fn provider_tags(env: &dyn Env) -> Tags {
    let reader = Reader(env);
    let mut tags = Tags::new();
    for (key, extract) in PROVIDERS {
        if env.get(key).is_some() {
            tags.clear();
            extract(&reader, &mut tags);
        }
    }
    apply_user_supplied(env, &mut tags);
    normalize(&mut tags);
    if let Some(path) = tags.get("ci.workspace_path").cloned() {
        tags.insert("ci.workspace_path".into(), expand_home(&path, env));
    }
    tags.retain(|_, v| !v.is_empty());
    tags
}

pub fn apply_user_supplied(env: &dyn Env, tags: &mut Tags) {
    for (tag, var) in USER_SUPPLIED {
        if let Some(value) = env.get(var).filter(|v| !v.is_empty()) {
            tags.insert(tag.to_string(), value);
        }
    }
}

pub fn normalize(tags: &mut Tags) {
    if let Some(branch) = tags.get("git.branch").filter(|b| !b.is_empty()).cloned() {
        if branch.contains("refs/tags") || branch.contains("origin/tags") || branch.contains("refs/heads/tags") {
            tags.insert("git.tag".into(), normalize_ref(&branch));
        }
        tags.insert("git.branch".into(), normalize_ref(&branch));
    }
    for key in ["git.tag", "git.pull_request.base_branch"] {
        if let Some(value) = tags.get_mut(key) {
            *value = normalize_ref(value);
        }
    }
    for key in ["git.repository_url", "ci.pipeline.url", "ci.job.url", "_dd.ci.env_vars"] {
        if let Some(value) = tags.get_mut(key) {
            *value = filter_sensitive_info(value);
        }
    }
    for key in [
        "git.commit.sha",
        "git.commit.head.sha",
        "git.pull_request.base_branch_sha",
        "git.pull_request.base_branch_head_sha",
        "ci.git.merge_commit_sha",
    ] {
        if let Some(value) = tags.get_mut(key) {
            if is_full_commit_sha(value) {
                value.make_ascii_lowercase();
            }
        }
    }
}

fn is_full_commit_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_ascii_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

fn is_pull_request_merge_ref(value: &str) -> bool {
    value
        .strip_prefix("refs/pull/")
        .and_then(|rest| rest.strip_suffix("/merge"))
        .is_some_and(is_ascii_digits)
}

fn put_merge_commit_sha(tags: &mut Tags, sha: String) {
    if is_full_commit_sha(&sha) {
        put(tags, "ci.git.merge_commit_sha", sha);
    }
}

pub fn normalize_ref(name: &str) -> String {
    let mut name = name;
    for prefix in ["refs/heads/", "refs/", "origin/", "tags/"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            name = rest;
        }
    }
    name.to_string()
}

/// Removes `user:password@` credentials after `http(s)://` and `ss(h)://` schemes.
pub fn filter_sensitive_info(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some((start, scheme_len)) = find_scheme(rest) {
        let after = start + scheme_len;
        out.push_str(&rest[..after]);
        let authority_end = rest[after..].find('/').map(|i| after + i).unwrap_or(rest.len());
        match rest[after..authority_end].rfind('@') {
            Some(at) => rest = &rest[after + at + 1..],
            None => rest = &rest[after..],
        }
    }
    out.push_str(rest);
    out
}

fn find_scheme(value: &str) -> Option<(usize, usize)> {
    ["https://", "http://", "ssh://", "ss://"]
        .iter()
        .filter_map(|scheme| value.find(scheme).map(|i| (i, scheme.len())))
        .min_by_key(|(i, len)| (*i, std::cmp::Reverse(*len)))
}

fn expand_home(path: &str, env: &dyn Env) -> String {
    let Some(rest) = path.strip_prefix('~') else {
        return path.to_string();
    };
    if !(rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\')) {
        return path.to_string();
    }
    match env.get("HOME").filter(|h| !h.is_empty()) {
        Some(home) => format!("{}{}", home.trim_end_matches('/'), rest),
        None => path.to_string(),
    }
}

fn put(tags: &mut Tags, key: &str, value: String) {
    tags.insert(key.to_string(), value);
}

fn split_branch_or_tag(value: String) -> (String, String) {
    if value.contains("tags/") {
        (String::new(), value)
    } else {
        (value, String::new())
    }
}

fn appveyor(e: &Reader<'_>, t: &mut Tags) {
    let url = format!(
        "https://ci.appveyor.com/project/{}/builds/{}",
        e.get("APPVEYOR_REPO_NAME"),
        e.get("APPVEYOR_BUILD_ID")
    );
    put(t, "ci.provider.name", "appveyor".into());
    let repo = if e.get("APPVEYOR_REPO_PROVIDER") == "github" {
        format!("https://github.com/{}.git", e.get("APPVEYOR_REPO_NAME"))
    } else {
        e.get("APPVEYOR_REPO_NAME")
    };
    put(t, "git.repository_url", repo);
    let commit = e.get("APPVEYOR_REPO_COMMIT");
    put(t, "git.commit.sha", commit.clone());
    put(
        t,
        "git.branch",
        e.first(&["APPVEYOR_PULL_REQUEST_HEAD_REPO_BRANCH", "APPVEYOR_REPO_BRANCH"]),
    );
    put(t, "git.tag", e.get("APPVEYOR_REPO_TAG_NAME"));
    put(t, "ci.workspace_path", e.get("APPVEYOR_BUILD_FOLDER"));
    put(t, "ci.pipeline.id", e.get("APPVEYOR_BUILD_ID"));
    put(t, "ci.pipeline.name", e.get("APPVEYOR_REPO_NAME"));
    put(t, "ci.pipeline.number", e.get("APPVEYOR_BUILD_NUMBER"));
    put(t, "ci.pipeline.url", url.clone());
    put(t, "ci.job.url", url);
    put(
        t,
        "git.commit.message",
        format!(
            "{}\n{}",
            e.get("APPVEYOR_REPO_COMMIT_MESSAGE"),
            e.get("APPVEYOR_REPO_COMMIT_MESSAGE_EXTENDED")
        ),
    );
    put(t, "git.commit.author.name", e.get("APPVEYOR_REPO_COMMIT_AUTHOR"));
    put(t, "git.commit.author.email", e.get("APPVEYOR_REPO_COMMIT_AUTHOR_EMAIL"));
    put(t, "git.pull_request.base_branch", e.get("APPVEYOR_REPO_BRANCH"));
    let head = e.get("APPVEYOR_PULL_REQUEST_HEAD_COMMIT");
    let pr_number = e.get("APPVEYOR_PULL_REQUEST_NUMBER");
    if is_ascii_digits(&pr_number) && is_full_commit_sha(&head) && !commit.eq_ignore_ascii_case(&head) {
        put_merge_commit_sha(t, commit);
    }
    put(t, "git.commit.head.sha", head);
    put(t, "pr.number", pr_number);
}

fn azure_pipelines(e: &Reader<'_>, t: &mut Tags) {
    let base = format!(
        "{}{}/_build/results?buildId={}",
        e.get("SYSTEM_TEAMFOUNDATIONSERVERURI"),
        e.get("SYSTEM_TEAMPROJECTID"),
        e.get("BUILD_BUILDID")
    );
    let job_url = format!(
        "{base}&view=logs&j={}&t={}",
        e.get("SYSTEM_JOBID"),
        e.get("SYSTEM_TASKINSTANCEID")
    );
    let (branch, tag) = split_branch_or_tag(e.first(&[
        "SYSTEM_PULLREQUEST_SOURCEBRANCH",
        "BUILD_SOURCEBRANCH",
        "BUILD_SOURCEBRANCHNAME",
    ]));
    put(t, "ci.provider.name", "azurepipelines".into());
    put(t, "ci.workspace_path", e.get("BUILD_SOURCESDIRECTORY"));
    put(t, "ci.pipeline.id", e.get("BUILD_BUILDID"));
    put(t, "ci.pipeline.name", e.get("BUILD_DEFINITIONNAME"));
    put(t, "ci.pipeline.number", e.get("BUILD_BUILDID"));
    put(t, "ci.pipeline.url", base);
    put(t, "ci.stage.name", e.get("SYSTEM_STAGEDISPLAYNAME"));
    put(t, "ci.job.id", e.get("SYSTEM_JOBID"));
    put(t, "ci.job.name", e.get("SYSTEM_JOBDISPLAYNAME"));
    put(t, "ci.job.url", job_url);
    put(
        t,
        "git.repository_url",
        e.first(&["SYSTEM_PULLREQUEST_SOURCEREPOSITORYURI", "BUILD_REPOSITORY_URI"]),
    );
    let source_commit = e.get("SYSTEM_PULLREQUEST_SOURCECOMMITID");
    let source_version = e.get("BUILD_SOURCEVERSION");
    put(
        t,
        "git.commit.sha",
        e.first(&["SYSTEM_PULLREQUEST_SOURCECOMMITID", "BUILD_SOURCEVERSION"]),
    );
    put(t, "git.commit.head.sha", source_commit);
    if e.get("BUILD_REASON") == "PullRequest" && is_pull_request_merge_ref(&e.get("BUILD_SOURCEBRANCH")) {
        put_merge_commit_sha(t, source_version);
    }
    put(t, "git.branch", branch);
    put(t, "git.tag", tag);
    put(t, "git.commit.message", e.get("BUILD_SOURCEVERSIONMESSAGE"));
    put(t, "git.commit.author.name", e.get("BUILD_REQUESTEDFORID"));
    put(t, "git.commit.author.email", e.get("BUILD_REQUESTEDFOREMAIL"));
    put(
        t,
        "_dd.ci.env_vars",
        e.env_json(&["SYSTEM_TEAMPROJECTID", "BUILD_BUILDID", "SYSTEM_JOBID"]),
    );
    put(
        t,
        "git.pull_request.base_branch",
        e.get("SYSTEM_PULLREQUEST_TARGETBRANCH"),
    );
    put(t, "pr.number", e.get("SYSTEM_PULLREQUEST_PULLREQUESTNUMBER"));
}

fn bitrise(e: &Reader<'_>, t: &mut Tags) {
    put(t, "ci.provider.name", "bitrise".into());
    put(t, "git.repository_url", e.get("GIT_REPOSITORY_URL"));
    put(
        t,
        "git.commit.sha",
        e.first(&["BITRISE_GIT_COMMIT", "GIT_CLONE_COMMIT_HASH"]),
    );
    put(
        t,
        "git.branch",
        e.first(&["BITRISEIO_PULL_REQUEST_HEAD_BRANCH", "BITRISE_GIT_BRANCH"]),
    );
    put(t, "git.tag", e.get("BITRISE_GIT_TAG"));
    put(t, "ci.workspace_path", e.get("BITRISE_SOURCE_DIR"));
    put(t, "ci.pipeline.id", e.get("BITRISE_BUILD_SLUG"));
    put(t, "ci.pipeline.name", e.get("BITRISE_TRIGGERED_WORKFLOW_ID"));
    put(t, "ci.pipeline.number", e.get("BITRISE_BUILD_NUMBER"));
    put(t, "ci.pipeline.url", e.get("BITRISE_BUILD_URL"));
    put(t, "git.commit.message", e.get("BITRISE_GIT_MESSAGE"));
    put(t, "git.pull_request.base_branch", e.get("BITRISEIO_GIT_BRANCH_DEST"));
    put(t, "pr.number", e.get("BITRISE_PULL_REQUEST"));
}

fn bitbucket(e: &Reader<'_>, t: &mut Tags) {
    let url = format!(
        "https://bitbucket.org/{}/addon/pipelines/home#!/results/{}",
        e.get("BITBUCKET_REPO_FULL_NAME"),
        e.get("BITBUCKET_BUILD_NUMBER")
    );
    put(t, "ci.provider.name", "bitbucket".into());
    put(
        t,
        "git.repository_url",
        e.first(&["BITBUCKET_GIT_SSH_ORIGIN", "BITBUCKET_GIT_HTTP_ORIGIN"]),
    );
    put(t, "git.commit.sha", e.get("BITBUCKET_COMMIT"));
    put(t, "git.branch", e.get("BITBUCKET_BRANCH"));
    put(t, "git.tag", e.get("BITBUCKET_TAG"));
    put(t, "ci.workspace_path", e.get("BITBUCKET_CLONE_DIR"));
    put(
        t,
        "ci.pipeline.id",
        e.get("BITBUCKET_PIPELINE_UUID")
            .trim_matches(|c| c == '{' || c == '}')
            .to_string(),
    );
    put(t, "ci.pipeline.number", e.get("BITBUCKET_BUILD_NUMBER"));
    put(t, "ci.pipeline.name", e.get("BITBUCKET_REPO_FULL_NAME"));
    put(t, "ci.pipeline.url", url.clone());
    put(t, "ci.job.url", url);
    put(
        t,
        "git.pull_request.base_branch",
        e.get("BITBUCKET_PR_DESTINATION_BRANCH"),
    );
    put(t, "pr.number", e.get("BITBUCKET_PR_ID"));
}

fn buddy(e: &Reader<'_>, t: &mut Tags) {
    put(t, "ci.provider.name", "buddy".into());
    put(
        t,
        "ci.pipeline.id",
        format!("{}/{}", e.get("BUDDY_PIPELINE_ID"), e.get("BUDDY_EXECUTION_ID")),
    );
    put(t, "ci.pipeline.name", e.get("BUDDY_PIPELINE_NAME"));
    put(t, "ci.pipeline.number", e.get("BUDDY_EXECUTION_ID"));
    put(t, "ci.pipeline.url", e.get("BUDDY_EXECUTION_URL"));
    put(t, "git.commit.sha", e.get("BUDDY_EXECUTION_REVISION"));
    put(t, "git.repository_url", e.get("BUDDY_SCM_URL"));
    put(t, "git.branch", e.get("BUDDY_EXECUTION_BRANCH"));
    put(t, "git.tag", e.get("BUDDY_EXECUTION_TAG"));
    put(t, "git.commit.message", e.get("BUDDY_EXECUTION_REVISION_MESSAGE"));
    put(
        t,
        "git.commit.committer.name",
        e.get("BUDDY_EXECUTION_REVISION_COMMITTER_NAME"),
    );
    put(
        t,
        "git.commit.committer.email",
        e.get("BUDDY_EXECUTION_REVISION_COMMITTER_EMAIL"),
    );
    put(t, "git.pull_request.base_branch", e.get("BUDDY_RUN_PR_BASE_BRANCH"));
    put(t, "pr.number", e.get("BUDDY_RUN_PR_NO"));
}

fn buildkite(e: &Reader<'_>, t: &mut Tags) {
    put(t, "git.branch", e.get("BUILDKITE_BRANCH"));
    put(t, "git.commit.sha", e.get("BUILDKITE_COMMIT"));
    put(t, "git.repository_url", e.get("BUILDKITE_REPO"));
    put(t, "git.tag", e.get("BUILDKITE_TAG"));
    put(t, "ci.pipeline.id", e.get("BUILDKITE_BUILD_ID"));
    put(t, "ci.pipeline.name", e.get("BUILDKITE_PIPELINE_SLUG"));
    put(t, "ci.pipeline.display_name", e.get("BUILDKITE_PIPELINE_NAME"));
    put(t, "ci.pipeline.number", e.get("BUILDKITE_BUILD_NUMBER"));
    put(t, "ci.pipeline.url", e.get("BUILDKITE_BUILD_URL"));
    put(t, "ci.job.id", e.get("BUILDKITE_JOB_ID"));
    put(
        t,
        "ci.job.url",
        format!("{}#{}", e.get("BUILDKITE_BUILD_URL"), e.get("BUILDKITE_JOB_ID")),
    );
    put(t, "ci.provider.name", "buildkite".into());
    put(t, "ci.workspace_path", e.get("BUILDKITE_BUILD_CHECKOUT_PATH"));
    put(t, "git.commit.message", e.get("BUILDKITE_MESSAGE"));
    put(t, "git.commit.author.name", e.get("BUILDKITE_BUILD_AUTHOR"));
    put(t, "git.commit.author.email", e.get("BUILDKITE_BUILD_AUTHOR_EMAIL"));
    put(t, "ci.node.name", e.get("BUILDKITE_AGENT_ID"));
    put(
        t,
        "_dd.ci.env_vars",
        e.env_json(&["BUILDKITE_BUILD_ID", "BUILDKITE_JOB_ID"]),
    );
    let mut labels: Vec<String> =
        e.0.vars()
            .into_iter()
            .filter_map(|(k, v)| {
                k.strip_prefix("BUILDKITE_AGENT_META_DATA_")
                    .map(|rest| format!("{rest}:{v}").to_lowercase())
            })
            .collect();
    if !labels.is_empty() {
        labels.sort_by(|a, b| b.cmp(a));
        put(t, "ci.node.labels", serde_json::to_string(&labels).unwrap_or_default());
    }
    put(
        t,
        "git.pull_request.base_branch",
        e.get("BUILDKITE_PULL_REQUEST_BASE_BRANCH"),
    );
    put(t, "pr.number", e.get("BUILDKITE_PULL_REQUEST"));
}

fn circleci(e: &Reader<'_>, t: &mut Tags) {
    put(t, "ci.provider.name", "circleci".into());
    put(t, "git.repository_url", e.get("CIRCLE_REPOSITORY_URL"));
    put(t, "git.commit.sha", e.get("CIRCLE_SHA1"));
    put(t, "git.tag", e.get("CIRCLE_TAG"));
    put(t, "git.branch", e.get("CIRCLE_BRANCH"));
    put(t, "ci.workspace_path", e.get("CIRCLE_WORKING_DIRECTORY"));
    put(t, "ci.pipeline.id", e.get("CIRCLE_WORKFLOW_ID"));
    put(t, "ci.pipeline.name", e.get("CIRCLE_PROJECT_REPONAME"));
    put(t, "ci.pipeline.number", e.get("CIRCLE_BUILD_NUM"));
    put(
        t,
        "ci.pipeline.url",
        format!(
            "https://app.circleci.com/pipelines/workflows/{}",
            e.get("CIRCLE_WORKFLOW_ID")
        ),
    );
    put(t, "ci.job.name", e.get("CIRCLE_JOB"));
    put(t, "ci.job.id", e.get("CIRCLE_BUILD_NUM"));
    put(t, "ci.job.url", e.get("CIRCLE_BUILD_URL"));
    put(t, "pr.number", e.get("CIRCLE_PR_NUMBER"));
    put(
        t,
        "_dd.ci.env_vars",
        e.env_json(&["CIRCLE_BUILD_NUM", "CIRCLE_WORKFLOW_ID"]),
    );
}

fn github_actions(e: &Reader<'_>, t: &mut Tags) {
    let (branch, tag) = split_branch_or_tag(e.first(&["GITHUB_HEAD_REF", "GITHUB_REF"]));
    let mut server = e.get("GITHUB_SERVER_URL");
    if server.is_empty() {
        server = "https://github.com".into();
    }
    let repository = format!("{}/{}", server.trim_end_matches('/'), e.get("GITHUB_REPOSITORY"));
    let pipeline_id = e.get("GITHUB_RUN_ID");
    let sha = e.get("GITHUB_SHA");
    put(t, "ci.provider.name", "github".into());
    put(t, "git.repository_url", format!("{repository}.git"));
    put(t, "git.commit.sha", sha.clone());
    if is_pull_request_merge_ref(&e.get("GITHUB_REF")) {
        put_merge_commit_sha(t, sha.clone());
    }
    put(t, "git.branch", branch);
    put(t, "git.tag", tag);
    put(t, "ci.workspace_path", e.get("GITHUB_WORKSPACE"));
    put(t, "ci.pipeline.number", e.get("GITHUB_RUN_NUMBER"));
    put(t, "ci.pipeline.name", e.get("GITHUB_WORKFLOW"));
    if !pipeline_id.is_empty() {
        put(t, "ci.pipeline.id", pipeline_id.clone());
        let attempt = e.get("GITHUB_RUN_ATTEMPT");
        let url = if attempt.is_empty() {
            format!("{repository}/actions/runs/{pipeline_id}")
        } else {
            format!("{repository}/actions/runs/{pipeline_id}/attempts/{attempt}")
        };
        put(t, "ci.pipeline.url", url);
    }
    let job_name = e.get("GITHUB_JOB");
    let job_id = e.get("JOB_CHECK_RUN_ID").trim().to_string();
    put(t, "ci.job.name", job_name.clone());
    if !job_id.is_empty() && job_id.bytes().all(|b| b.is_ascii_digit()) && !pipeline_id.is_empty() {
        put(
            t,
            "ci.job.url",
            format!("{repository}/actions/runs/{pipeline_id}/job/{job_id}"),
        );
        put(t, "ci.job.id", job_id);
    } else {
        put(t, "ci.job.id", job_name);
        put(t, "ci.job.url", format!("{repository}/commit/{sha}/checks"));
    }
    put(
        t,
        "_dd.ci.env_vars",
        e.env_json(&[
            "GITHUB_SERVER_URL",
            "GITHUB_REPOSITORY",
            "GITHUB_RUN_ID",
            "GITHUB_RUN_ATTEMPT",
        ]),
    );
    let event_path = e.get("GITHUB_EVENT_PATH");
    if !event_path.is_empty() {
        if let Some(event) = std::fs::read_to_string(&event_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        {
            let field = |path: &str| event.pointer(path).and_then(Value::as_str).unwrap_or("").to_string();
            put(t, "git.commit.head.sha", field("/pull_request/head/sha"));
            put(
                t,
                "git.pull_request.base_branch_head_sha",
                field("/pull_request/base/sha"),
            );
            put(t, "git.pull_request.base_branch", field("/pull_request/base/ref"));
            if let Some(number) = event.get("number").and_then(Value::as_f64) {
                put(t, "pr.number", format!("{}", number as i64));
            }
        }
    }
    if t.get("git.pull_request.base_branch").is_none_or(|v| v.is_empty()) {
        put(t, "git.pull_request.base_branch", e.get("GITHUB_BASE_REF"));
    }
}

fn gitlab(e: &Reader<'_>, t: &mut Tags) {
    put(t, "ci.provider.name", "gitlab".into());
    put(t, "git.repository_url", e.get("CI_REPOSITORY_URL"));
    let commit = e.get("CI_COMMIT_SHA");
    let pr_number = e.get("CI_MERGE_REQUEST_IID");
    put(t, "git.commit.sha", commit.clone());
    if !pr_number.trim().is_empty()
        && matches!(
            e.get("CI_MERGE_REQUEST_EVENT_TYPE").as_str(),
            "merged_result" | "merge_train"
        )
    {
        put_merge_commit_sha(t, commit);
    }
    put(t, "git.branch", e.first(&["CI_COMMIT_BRANCH", "CI_COMMIT_REF_NAME"]));
    put(t, "git.tag", e.get("CI_COMMIT_TAG"));
    put(t, "ci.workspace_path", e.get("CI_PROJECT_DIR"));
    put(t, "ci.pipeline.id", e.get("CI_PIPELINE_ID"));
    put(t, "ci.pipeline.name", e.get("CI_PROJECT_PATH"));
    put(t, "ci.pipeline.number", e.get("CI_PIPELINE_IID"));
    put(t, "ci.pipeline.url", e.get("CI_PIPELINE_URL"));
    put(t, "ci.job.url", e.get("CI_JOB_URL"));
    put(t, "ci.job.id", e.get("CI_JOB_ID"));
    put(t, "ci.job.name", e.get("CI_JOB_NAME"));
    put(t, "ci.stage.name", e.get("CI_JOB_STAGE"));
    put(t, "git.commit.message", e.get("CI_COMMIT_MESSAGE"));
    put(t, "ci.node.name", e.get("CI_RUNNER_ID"));
    put(t, "ci.node.labels", e.get("CI_RUNNER_TAGS"));
    let author = e.get("CI_COMMIT_AUTHOR");
    let mut parts = author.split(['<', '>']).filter(|s| !s.is_empty());
    put(
        t,
        "git.commit.author.name",
        parts.next().unwrap_or("").trim().to_string(),
    );
    put(
        t,
        "git.commit.author.email",
        parts.next().unwrap_or("").trim().to_string(),
    );
    put(t, "git.commit.author.date", e.get("CI_COMMIT_TIMESTAMP"));
    put(
        t,
        "_dd.ci.env_vars",
        e.env_json(&["CI_PROJECT_URL", "CI_PIPELINE_ID", "CI_JOB_ID"]),
    );
    put(t, "git.commit.head.sha", e.get("CI_MERGE_REQUEST_SOURCE_BRANCH_SHA"));
    put(
        t,
        "git.pull_request.base_branch_head_sha",
        e.get("CI_MERGE_REQUEST_TARGET_BRANCH_SHA"),
    );
    put(
        t,
        "git.pull_request.base_branch_sha",
        e.get("CI_MERGE_REQUEST_DIFF_BASE_SHA"),
    );
    put(
        t,
        "git.pull_request.base_branch",
        e.get("CI_MERGE_REQUEST_TARGET_BRANCH_NAME"),
    );
    put(t, "pr.number", e.get("CI_MERGE_REQUEST_IID"));
}

fn jenkins(e: &Reader<'_>, t: &mut Tags) {
    put(t, "ci.provider.name", "jenkins".into());
    put(t, "git.repository_url", e.first(&["GIT_URL", "GIT_URL_1"]));
    put(t, "git.commit.sha", e.get("GIT_COMMIT"));
    let branch_or_tag = e.get("GIT_BRANCH");
    let job_name = e.0.get("JOB_NAME");
    let mut name = job_name.clone().unwrap_or_default();
    if branch_or_tag.contains("tags/") {
        put(t, "git.tag", branch_or_tag);
    } else {
        name = name.replace(&format!("/{}", normalize_ref(&branch_or_tag)), "");
        put(t, "git.branch", branch_or_tag);
    }
    if job_name.is_some() {
        name = name
            .split('/')
            .enumerate()
            .filter(|(i, segment)| *i == 0 || !segment.contains('='))
            .map(|(_, segment)| segment)
            .collect::<Vec<_>>()
            .join("/");
    }
    put(t, "ci.workspace_path", e.get("WORKSPACE"));
    put(t, "ci.pipeline.id", e.get("BUILD_TAG"));
    put(t, "ci.pipeline.number", e.get("BUILD_NUMBER"));
    put(t, "ci.pipeline.name", name);
    put(t, "ci.pipeline.url", e.get("BUILD_URL"));
    put(t, "ci.node.name", e.get("NODE_NAME"));
    put(t, "pr.number", e.get("CHANGE_ID"));
    put(t, "git.pull_request.base_branch", e.get("CHANGE_TARGET"));
    put(
        t,
        "_dd.ci.env_vars",
        e.env_json(&["DD_CUSTOM_TRACE_ID", "DD_CUSTOM_PARENT_ID"]),
    );
    let labels = e.get("NODE_LABELS");
    if !labels.is_empty() {
        let items: Vec<&str> = labels.split(' ').collect();
        put(t, "ci.node.labels", serde_json::to_string(&items).unwrap_or_default());
    }
}

fn teamcity(e: &Reader<'_>, t: &mut Tags) {
    put(t, "ci.provider.name", "teamcity".into());
    put(t, "ci.job.url", e.get("BUILD_URL"));
    put(t, "ci.job.name", e.get("TEAMCITY_BUILDCONF_NAME"));
    put(t, "pr.number", e.get("TEAMCITY_PULLREQUEST_NUMBER"));
    put(
        t,
        "git.pull_request.base_branch",
        e.get("TEAMCITY_PULLREQUEST_TARGET_BRANCH"),
    );
}

fn codefresh(e: &Reader<'_>, t: &mut Tags) {
    put(t, "ci.provider.name", "codefresh".into());
    put(t, "ci.pipeline.id", e.get("CF_BUILD_ID"));
    put(t, "ci.pipeline.name", e.get("CF_PIPELINE_NAME"));
    put(t, "ci.pipeline.url", e.get("CF_BUILD_URL"));
    put(t, "ci.job.name", e.get("CF_STEP_NAME"));
    put(t, "_dd.ci.env_vars", e.env_json(&["CF_BUILD_ID"]));
    let branch = e.get("CF_BRANCH");
    let key = if branch.contains("tags/") {
        "git.tag"
    } else {
        "git.branch"
    };
    put(t, key, normalize_ref(&branch));
    put(t, "git.pull_request.base_branch", e.get("CF_PULL_REQUEST_TARGET"));
    put(t, "pr.number", e.get("CF_PULL_REQUEST_NUMBER"));
}

fn travis(e: &Reader<'_>, t: &mut Tags) {
    let mut slug = e.get("TRAVIS_PULL_REQUEST_SLUG");
    if slug.trim().is_empty() {
        slug = e.get("TRAVIS_REPO_SLUG");
    }
    put(t, "ci.provider.name", "travisci".into());
    put(t, "git.repository_url", format!("https://github.com/{slug}.git"));
    let commit = e.get("TRAVIS_COMMIT");
    let pr_number = e.get("TRAVIS_PULL_REQUEST");
    put(t, "git.commit.sha", commit.clone());
    if e.get("TRAVIS_EVENT_TYPE") == "pull_request" && is_ascii_digits(&pr_number) {
        put_merge_commit_sha(t, commit);
    }
    put(t, "git.tag", e.get("TRAVIS_TAG"));
    put(
        t,
        "git.branch",
        e.first(&["TRAVIS_PULL_REQUEST_BRANCH", "TRAVIS_BRANCH"]),
    );
    put(t, "ci.workspace_path", e.get("TRAVIS_BUILD_DIR"));
    put(t, "ci.pipeline.id", e.get("TRAVIS_BUILD_ID"));
    put(t, "ci.pipeline.number", e.get("TRAVIS_BUILD_NUMBER"));
    put(t, "ci.pipeline.name", slug);
    put(t, "ci.pipeline.url", e.get("TRAVIS_BUILD_WEB_URL"));
    put(t, "ci.job.url", e.get("TRAVIS_JOB_WEB_URL"));
    put(t, "git.commit.message", e.get("TRAVIS_COMMIT_MESSAGE"));
    put(t, "git.pull_request.base_branch", e.get("TRAVIS_BRANCH"));
    put(t, "git.commit.head.sha", e.get("TRAVIS_PULL_REQUEST_SHA"));
    put(t, "pr.number", e.get("TRAVIS_PULL_REQUEST"));
}

fn aws_codepipeline(e: &Reader<'_>, t: &mut Tags) {
    if !e.get("CODEBUILD_INITIATOR").starts_with("codepipeline") {
        return;
    }
    put(t, "ci.provider.name", "awscodepipeline".into());
    put(t, "ci.pipeline.id", e.get("DD_PIPELINE_EXECUTION_ID"));
    put(t, "ci.job.id", e.get("DD_ACTION_EXECUTION_ID"));
    put(
        t,
        "_dd.ci.env_vars",
        e.env_json(&[
            "CODEBUILD_BUILD_ARN",
            "DD_ACTION_EXECUTION_ID",
            "DD_PIPELINE_EXECUTION_ID",
        ]),
    );
}

fn drone(e: &Reader<'_>, t: &mut Tags) {
    put(t, "ci.provider.name", "drone".into());
    put(t, "git.branch", e.get("DRONE_BRANCH"));
    put(t, "git.commit.sha", e.get("DRONE_COMMIT_SHA"));
    put(t, "git.repository_url", e.get("DRONE_GIT_HTTP_URL"));
    put(t, "git.tag", e.get("DRONE_TAG"));
    put(t, "ci.pipeline.number", e.get("DRONE_BUILD_NUMBER"));
    put(t, "ci.pipeline.url", e.get("DRONE_BUILD_LINK"));
    put(t, "git.commit.message", e.get("DRONE_COMMIT_MESSAGE"));
    put(t, "git.commit.author.name", e.get("DRONE_COMMIT_AUTHOR_NAME"));
    put(t, "git.commit.author.email", e.get("DRONE_COMMIT_AUTHOR_EMAIL"));
    put(t, "ci.workspace_path", e.get("DRONE_WORKSPACE"));
    put(t, "ci.job.name", e.get("DRONE_STEP_NAME"));
    put(t, "ci.stage.name", e.get("DRONE_STAGE_NAME"));
    put(t, "pr.number", e.get("DRONE_PULL_REQUEST"));
    put(t, "git.pull_request.base_branch", e.get("DRONE_TARGET_BRANCH"));
}

const COMMIT_TAGS: [&str; 8] = [
    "git.commit.sha",
    "git.commit.author.name",
    "git.commit.author.email",
    "git.commit.author.date",
    "git.commit.committer.name",
    "git.commit.committer.email",
    "git.commit.committer.date",
    "git.commit.message",
];

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

const HEAD_REV_PARSE: [&str; 5] = ["rev-parse", "--show-toplevel", "HEAD", "--abbrev-ref", "HEAD"];

fn parse_head(output: &str) -> Option<(&str, &str, &str)> {
    let mut lines = output.lines();
    let head = (lines.next()?, lines.next()?, lines.next()?);
    lines.next().is_none().then_some(head)
}

/// Environment settings that change the checkout `rev-parse` describes: git's own
/// repository-local list, the discovery settings and the config overrides.
#[cfg(unix)]
const GIT_SETTINGS: [&str; 23] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
    "GIT_REFERENCE_BACKEND",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_NAMESPACE",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_TEST_ASSUME_DIFFERENT_OWNER",
];

#[cfg(unix)]
const HEAD_LIMIT: u64 = 256;
#[cfg(unix)]
const CONFIG_LIMIT: u64 = 64 * 1024;
#[cfg(unix)]
const INCLUDE_LIMIT: usize = 4;
#[cfg(unix)]
const PACKED_REFS_LIMIT: u64 = 1024 * 1024;

/// The `rev-parse` tuple of an ordinary checkout, next to a fingerprint of the git
/// metadata it was read from, so that editing that metadata misses the cache.
#[derive(Clone)]
struct NativeHead {
    root: String,
    sha: String,
    branch: String,
    files: Value,
}

/// Reads the `rev-parse` tuple from the files of an ordinary checkout, so that a
/// cache hit runs no git. Anything this does not read exactly returns `None`.
#[cfg(unix)]
fn native_head(dir: &Path, env: &dyn Env) -> Option<NativeHead> {
    use std::os::unix::fs::MetadataExt;

    if GIT_SETTINGS.iter().any(|key| env.is_set(key)) {
        return None;
    }
    let cwd = dir.canonicalize().ok()?;
    if cwd.components().any(|component| component.as_os_str() == ".git") {
        return None;
    }
    let device = std::fs::metadata(&cwd).ok()?.dev();
    let mut found = None;
    for root in cwd.ancestors() {
        if !std::fs::metadata(root).is_ok_and(|metadata| metadata.dev() == device) {
            break;
        }
        if root.join(".git").symlink_metadata().is_ok() {
            found = Some(root);
            break;
        }
        // A bare repository, or a linked worktree's administration directory, which
        // git treats as a git directory too.
        let present = |entries: &[&str]| entries.iter().all(|entry| root.join(entry).symlink_metadata().is_ok());
        if present(&["HEAD", "objects", "refs"]) || present(&["HEAD", "commondir"]) {
            return None;
        }
    }
    let root = found?;
    let root_text = root.to_str()?;
    if root_text.chars().any(char::is_control) {
        return None;
    }
    let uid = unsafe { libc::geteuid() };
    if std::fs::metadata(root).ok()?.uid() != uid {
        return None;
    }
    let git_dir = root.join(".git");
    let git_metadata = git_dir.symlink_metadata().ok()?;
    if !git_metadata.file_type().is_dir() || git_metadata.uid() != uid {
        return None;
    }
    if git_dir.join("commondir").symlink_metadata().is_ok() || !is_file(&git_dir.join("HEAD")) {
        return None;
    }
    let shallow = match git_dir.join("shallow").symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Some(metadata),
        Ok(_) => return None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    let directories = ["objects", "refs"].map(|entry| directory(&git_dir.join(entry)));
    let [Some(objects), Some(refs)] = directories else {
        return None;
    };
    let (config, config_metadata) = read_text(&git_dir.join("config"), CONFIG_LIMIT).ok()?;
    let includes = config_includes(&config, true)?;
    let include_files = includes
        .paths
        .iter()
        .map(|path| include_fingerprint(path, &git_dir, env))
        .collect::<Option<Vec<Value>>>()?;
    let (head, head_metadata) = read_text(&git_dir.join("HEAD"), HEAD_LIMIT).ok()?;
    let head = head.strip_suffix('\n').unwrap_or(&head);
    // The literal `HEAD` argument of `--abbrev-ref` is ambiguous under the same rules,
    // except for `.git/HEAD` itself, which is the reference being resolved.
    let mut ambiguous = [
        "refs/HEAD",
        "refs/tags/HEAD",
        "refs/heads/HEAD",
        "refs/remotes/HEAD",
        "refs/remotes/HEAD/HEAD",
    ]
    .map(String::from)
    .to_vec();
    // A detached head reads the commit it names, which `--abbrev-ref` reports as `HEAD`.
    let (sha, branch) = match head.strip_prefix("ref: refs/heads/") {
        Some(branch) if valid_branch(branch) => {
            let reference = git_dir.join("refs/heads").join(branch);
            if !is_file(&reference) {
                return None;
            }
            let (sha, _) = read_text(&reference, HEAD_LIMIT).ok()?;
            let sha = sha.strip_suffix('\n').unwrap_or(&sha);
            if !object_id(sha) {
                return None;
            }
            ambiguous.extend([
                format!("refs/{branch}"),
                format!("refs/tags/{branch}"),
                format!("refs/remotes/{branch}"),
                format!("refs/remotes/{branch}/HEAD"),
                branch.to_string(),
            ]);
            (sha.to_string(), branch.to_string())
        }
        Some(_) => return None,
        None if object_id(head) => (head.to_string(), "HEAD".to_string()),
        None => return None,
    };
    if ambiguous
        .iter()
        .any(|path| git_dir.join(path).symlink_metadata().is_ok())
    {
        return None;
    }
    let (packed, packed_metadata) = match read_text(&git_dir.join("packed-refs"), PACKED_REFS_LIMIT) {
        Ok((packed, metadata)) => (packed, Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (String::new(), None),
        Err(_) => return None,
    };
    if packed_collision(&packed, &ambiguous) {
        return None;
    }
    let mut files = vec![
        fingerprint(&head_metadata),
        fingerprint(&config_metadata),
        shallow.as_ref().map_or(Value::Null, fingerprint),
        packed_metadata.as_ref().map_or(Value::Null, fingerprint),
        fingerprint(&objects),
        fingerprint(&refs),
    ];
    files.extend(include_files);
    if includes.include_if {
        files.push(json!(["PWD", env.get("PWD")]));
    }
    if includes.paths.iter().any(|path| path.starts_with("~/")) {
        files.push(json!(["HOME", env.get("HOME")]));
    }
    Some(NativeHead {
        root: root_text.to_string(),
        sha,
        branch,
        files: json!(files),
    })
}

/// A full object id, in the lowercase hexadecimal git writes it.
#[cfg(unix)]
fn object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The fingerprint of an include file `.git/config` names, or of its absence.
#[cfg(unix)]
fn include_fingerprint(value: &str, git_dir: &Path, env: &dyn Env) -> Option<Value> {
    let path = include_path(value, git_dir, env)?;
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {
            let (text, metadata) = read_text(&path, CONFIG_LIMIT).ok()?;
            config_supported(&text).then(|| fingerprint(&metadata))
        }
        Ok(_) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(Value::Null),
        Err(_) => None,
    }
}

/// The file `include.path` names: absolute, `~/` against `HOME`, otherwise relative
/// to the config that names it. Values git strips as a comment or expands itself are
/// not read.
#[cfg(unix)]
fn include_path(value: &str, git_dir: &Path, env: &dyn Env) -> Option<std::path::PathBuf> {
    if !literal_path(value) {
        return None;
    }
    if let Some(rest) = value.strip_prefix("~/") {
        let home = env
            .get("HOME")
            .filter(|home| home.starts_with('/') && literal_path(home))?;
        return Some(Path::new(&home).join(rest));
    }
    if value.starts_with('~') {
        return None;
    }
    let path = Path::new(value);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        git_dir.join(path)
    })
}

/// Whether git reads the value exactly as written: no comment, quote, escape or
/// `%(prefix)` for it to expand, and no path component either side would collapse.
#[cfg(unix)]
fn literal_path(value: &str) -> bool {
    let rest = value.strip_prefix('/').unwrap_or(value);
    value.bytes().all(|byte| byte.is_ascii_graphic())
        && !value.contains(['#', ';', '"', '\\', '%'])
        && rest.split('/').all(|component| !component.is_empty())
}

/// The metadata a cached entry depends on, taken from the files read for the head.
#[cfg(unix)]
fn fingerprint(metadata: &std::fs::Metadata) -> Value {
    use std::os::unix::fs::MetadataExt;

    // A directory's size can settle a few milliseconds after its entries change.
    let len = metadata.is_file().then_some(metadata.len());
    json!([
        len,
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
        metadata.ino(),
        metadata.mode(),
    ])
}

#[cfg(unix)]
fn read_text(path: &Path, limit: u64) -> std::io::Result<(String, std::fs::Metadata)> {
    use std::io::Read;

    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok((text, metadata))
}

#[cfg(unix)]
fn is_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|metadata| metadata.is_file())
}

#[cfg(unix)]
fn directory(path: &Path) -> Option<std::fs::Metadata> {
    path.symlink_metadata().ok().filter(std::fs::Metadata::is_dir)
}

#[cfg(unix)]
fn config_supported(config: &str) -> bool {
    config_includes(config, false).is_some()
}

#[cfg(unix)]
struct Includes {
    paths: Vec<String>,
    include_if: bool,
}

/// The include files a config names, when it may name them. The condition of an
/// `includeIf` is not evaluated: its target is read either way, so a target git does
/// not read still misses the cache when it changes.
#[cfg(unix)]
fn config_includes(config: &str, allow: bool) -> Option<Includes> {
    let mut section = String::new();
    let mut conditional = false;
    let mut paths = Vec::new();
    let mut include_if = false;
    for line in config.lines() {
        let line = line.trim_ascii();
        if line.is_empty() {
            continue;
        }
        if line.ends_with('\\') {
            return None;
        }
        if let Some(header) = line.strip_prefix('[') {
            let (name, rest) = header.split_once(']')?;
            if !rest.trim().is_empty() {
                return None;
            }
            let name = name.trim().to_ascii_lowercase();
            let (name, condition) = match name.split_once(char::is_whitespace) {
                Some((name, condition)) => (name, Some(condition.trim())),
                None => (name.as_str(), None),
            };
            section = name.to_string();
            include_if |= name == "includeif";
            conditional = match (name, condition) {
                ("include", None) => true,
                ("includeif", Some(condition)) => {
                    let condition = match condition.strip_prefix('"') {
                        Some(rest) => rest.strip_suffix('"')?,
                        None => condition,
                    };
                    // The pattern expands `~` against HOME and is matched against a
                    // path git builds from PWD.
                    condition
                        .strip_prefix("gitdir:")
                        .or_else(|| condition.strip_prefix("gitdir/i:"))
                        .is_some_and(|pattern| literal_path(pattern) && !pattern.contains('~'))
                }
                _ => false,
            };
            if !allow && matches!(name, "include" | "includeif") {
                return None;
            }
            continue;
        }
        if section.is_empty() {
            return None;
        }
        let (key, value) = match line.split_once('=') {
            Some((key, value)) => (key.trim_ascii(), Some(value.trim_ascii())),
            None => (line, None),
        };
        let key = key.to_ascii_lowercase();
        if matches!(section.as_str(), "include" | "includeif") {
            if key != "path" || !conditional {
                return None;
            }
            paths.push(value?.to_string());
            if paths.len() > INCLUDE_LIMIT {
                return None;
            }
            continue;
        }
        if section == "extensions" && key != "objectformat" {
            return None;
        }
        if section == "core" && key == "worktree" {
            return None;
        }
    }
    Some(Includes { paths, include_if })
}

/// Refs that make `--abbrev-ref` shorten the branch name or omit the `HEAD` line.
#[cfg(unix)]
fn packed_collision(packed: &str, ambiguous: &[String]) -> bool {
    packed.lines().any(|line| {
        line.split_once(' ')
            .is_some_and(|(_, name)| ambiguous.iter().any(|path| path == name))
    })
}

#[cfg(not(unix))]
fn native_head(_dir: &Path, _env: &dyn Env) -> Option<NativeHead> {
    None
}

#[cfg(unix)]
fn valid_branch(name: &str) -> bool {
    !name.is_empty()
        && name != "@"
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && name
            .chars()
            .all(|character| !character.is_control() && !" ~^:?*[\\".contains(character))
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.to_ascii_lowercase().ends_with(".lock"))
}

/// Reads git tags from the local repository. The remote URL and the commit
/// details are shared through `cache` by the agents that see the same checkout.
/// A native head that misses reads the details stored for `{root, sha, branch}`,
/// so that both keys serve the same tags for a commit.
pub fn local_git_tags(dir: &Path, cache: Option<&ReadCache>, env: &dyn Env) -> Tags {
    let native = cache.and_then(|_| native_head(dir, env));
    local_git_tags_with_head(dir, cache, native)
}

fn local_git_tags_with_head(dir: &Path, cache: Option<&ReadCache>, native: Option<NativeHead>) -> Tags {
    let mut tags = Tags::new();
    let mut rev_parse = None;
    let mut head = || rev_parse.get_or_insert_with(|| git(dir, &HEAD_REV_PARSE)).clone();
    let mut confirms = |root: &str, sha: &str, branch: &str| {
        head()
            .as_deref()
            .and_then(parse_head)
            .is_some_and(|actual| actual == (root, sha, branch))
    };
    let details = || {
        let mut details = remote_url(dir);
        details.extend(commit(dir));
        details
    };
    let fetch_details = || serde_json::to_value(details()).map(|value| (value, 0)).map_err(|_| ());
    if let (
        Some(shared),
        Some(NativeHead {
            root,
            sha,
            branch,
            files,
        }),
    ) = (cache, native)
    {
        let details_key = json!({ "root": root, "sha": sha, "branch": branch });
        let marker_key = json!({ "root": root, "sha": sha, "branch": branch, "files": files });
        // The marker only says git agreed, so the details keep their own lifetime.
        let confirmed = shared
            .get_or_fetch("git", &marker_key, || {
                confirms(&root, &sha, &branch).then_some((json!(true), 0)).ok_or(())
            })
            .is_ok_and(|(value, _)| value == json!(true));
        if confirmed {
            // These details are shared with main, so git has to confirm them again.
            let fetch_confirmed = || confirms(&root, &sha, &branch).then(fetch_details).unwrap_or(Err(()));
            let stored = shared
                .get_or_fetch("git", &details_key, fetch_confirmed)
                .ok()
                .and_then(|(value, _)| serde_json::from_value::<Tags>(value).ok());
            if let Some(stored) = stored {
                tags.insert("ci.workspace_path".into(), root);
                if branch != "HEAD" {
                    tags.insert("git.branch".into(), branch);
                }
                tags.extend(stored);
                return tags;
            }
        }
    }
    let output = head();
    let Some((root, sha, branch)) = output.as_deref().and_then(parse_head) else {
        if let Some(root) = git(dir, &["rev-parse", "--show-toplevel"]) {
            tags.insert("ci.workspace_path".into(), root);
            tags.extend(remote_url(dir));
        }
        return tags;
    };
    tags.insert("ci.workspace_path".into(), root.to_string());
    if branch != "HEAD" {
        tags.insert("git.branch".into(), branch.to_string());
    }
    let cached = cache
        .and_then(|cache| {
            let key = json!({ "root": root, "sha": sha, "branch": branch });
            cache.get_or_fetch("git", &key, fetch_details).ok()
        })
        .and_then(|(value, _)| serde_json::from_value(value).ok());
    let details = cached.unwrap_or_else(details);
    tags.extend(details);
    tags
}

fn remote_url(dir: &Path) -> Tags {
    git(dir, &["ls-remote", "--get-url"])
        .filter(|u| !u.is_empty() && u != "origin")
        .map(|url| Tags::from([("git.repository_url".to_string(), filter_sensitive_info(&url))]))
        .unwrap_or_default()
}

fn commit(dir: &Path) -> Tags {
    let Some(log) = git(
        dir,
        &[
            "log",
            "-1",
            "--format=%H%x00%an%x00%ae%x00%aI%x00%cn%x00%ce%x00%cI%x00%B",
        ],
    ) else {
        return Tags::new();
    };
    COMMIT_TAGS
        .iter()
        .zip(log.splitn(8, '\0'))
        .filter(|(_, value)| !value.trim().is_empty())
        .map(|(key, value)| (key.to_string(), value.trim().to_string()))
        .collect()
}

/// Provider tags, completed with local git data when it describes the same commit.
pub fn collect(env: &dyn Env, mut tags: Tags, dir: &Path, cache: Option<&ReadCache>) -> Tags {
    let complete = ["ci.workspace_path", "git.repository_url", "git.branch"]
        .iter()
        .chain(&COMMIT_TAGS)
        .all(|key| tags.contains_key(*key));
    let local = if complete {
        Tags::new()
    } else {
        local_git_tags(dir, cache, env)
    };
    let same_commit = match (tags.get("git.commit.sha"), local.get("git.commit.sha")) {
        (Some(ci), Some(git)) => ci == git,
        _ => true,
    };
    for (key, value) in local {
        let commit_specific = key.starts_with("git.commit.") || key == "git.branch";
        if !same_commit && commit_specific {
            continue;
        }
        tags.entry(key).or_insert(value);
    }
    apply_user_supplied(env, &mut tags);
    normalize(&mut tags);
    tags.retain(|_, v| !v.is_empty());
    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_credentials_from_urls() {
        assert_eq!(
            filter_sensitive_info("https://user:pwd@github.com/x.git"),
            "https://github.com/x.git"
        );
        assert_eq!(filter_sensitive_info("ssh://user@host:22/repo"), "ssh://host:22/repo");
        assert_eq!(
            filter_sensitive_info("git@github.com:org/repo.git"),
            "git@github.com:org/repo.git"
        );
        assert_eq!(
            filter_sensitive_info(r#"{"a":"https://u@x.com/p","b":"http://v@y.com"}"#),
            r#"{"a":"https://x.com/p","b":"http://y.com"}"#
        );
    }

    fn git_command(dir: &Path) -> std::process::Command {
        let mut command = std::process::Command::new("git");
        command
            .args([
                "-c",
                "init.defaultRefFormat=files",
                "-c",
                "init.defaultObjectFormat=sha1",
            ])
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DEFAULT_REF_FORMAT")
            .env_remove("GIT_DEFAULT_HASH");
        command
    }

    fn repo(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dd-test-git-{name}-{:x}", crate::ids::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let status = git_command(&dir)
                .args([
                    "-c",
                    "user.name=A",
                    "-c",
                    "user.email=a@x",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "git {args:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["remote", "add", "origin", "https://user:pwd@example.com/DataDog/a.git"]);
        dir
    }

    fn commit_all(dir: &Path) {
        let output = git_command(dir)
            .args([
                "-c",
                "user.name=A",
                "-c",
                "user.email=a@x",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(["commit", "-q", "--allow-empty", "-m", "first"])
            .output()
            .unwrap();
        assert!(output.status.success());
    }

    fn cache(dir: &Path) -> ReadCache {
        let config = crate::config::Config::from_lookup(|_| None);
        let scope = crate::read_cache::Scope::select(&Tags::new(), None, Some(1)).unwrap();
        ReadCache::new(dir.join("cache"), &scope, &config, "0.1.0")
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
    fn reads_local_git_tags() {
        let dir = repo("tags");
        let env = MapEnv(Tags::new());
        let empty = local_git_tags(&dir, None, &env);
        assert_eq!(empty["git.repository_url"], "https://example.com/DataDog/a.git");
        assert!(empty.contains_key("ci.workspace_path"));
        assert!(!empty.contains_key("git.commit.sha"));

        commit_all(&dir);
        let tags = local_git_tags(&dir, None, &env);
        assert_eq!(tags["git.repository_url"], "https://example.com/DataDog/a.git");
        assert_eq!(tags["git.branch"], "main");
        assert_eq!(tags["git.commit.sha"].len(), 40);
        assert_eq!(tags["git.commit.author.email"], "a@x");
        assert_eq!(tags["git.commit.message"], "first");
        let missing = std::env::temp_dir().join("dd-test-git-missing");
        assert!(local_git_tags(&missing, None, &env).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shares_local_git_tags_per_commit() {
        let dir = repo("shared");
        commit_all(&dir);
        let env = MapEnv(Tags::new());
        let cache = cache(&dir);
        let first = local_git_tags(&dir, Some(&cache), &env);
        assert_eq!(first, local_git_tags(&dir, None, &env));
        assert_eq!(
            local_git_tags(&dir, Some(&cache), &env),
            first,
            "the unchanged checkout is read from the cache"
        );

        assert!(git_command(&dir)
            .args(["remote", "set-url", "origin", "https://example.com/DataDog/b.git"])
            .status()
            .unwrap()
            .success());
        #[cfg(unix)]
        assert!(
            native_head(&dir, &env).is_some(),
            "the miss reads the key from the checkout"
        );
        assert_eq!(
            local_git_tags(&dir, Some(&cache), &env),
            first,
            "the same commit is read from the cache"
        );

        commit_all(&dir);
        let second = local_git_tags(&dir, Some(&cache), &env);
        assert_ne!(second["git.commit.sha"], first["git.commit.sha"]);
        assert_eq!(second, local_git_tags(&dir, None, &env));
        assert_ne!(second["git.repository_url"], first["git.repository_url"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_git_when_the_tags_are_supplied() {
        let dir = repo("supplied");
        commit_all(&dir);
        let mut supplied: Tags = ["ci.workspace_path", "git.repository_url", "git.branch"]
            .iter()
            .chain(&COMMIT_TAGS)
            .map(|key| (key.to_string(), format!("supplied {key}")))
            .collect();
        let env = MapEnv(Tags::new());
        let cache = cache(&dir);
        assert_eq!(collect(&env, supplied.clone(), &dir, Some(&cache)), supplied);
        assert!(!dir.join("cache").exists(), "git did not run, so nothing was cached");

        supplied.remove("git.commit.message");
        let tags = collect(&env, supplied, &dir, Some(&cache));
        assert!(dir.join("cache").exists(), "a missing tag makes git run");
        assert_eq!(tags["git.repository_url"], "supplied git.repository_url");
        assert!(
            !tags.contains_key("git.commit.message"),
            "local tags of another commit are not used"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalizes_refs() {
        assert_eq!(normalize_ref("refs/heads/main"), "main");
        assert_eq!(normalize_ref("origin/tags/v1"), "v1");
        assert_eq!(normalize_ref("feature/x"), "feature/x");
    }

    #[test]
    fn normalizes_commit_shas_and_head_override() {
        let sha1 = "B9F0FB3FDBb94c9d24b2c75b49663122a529e123";
        let sha256 = "0123456789ABCDEF0123456789abcdef0123456789ABCDEF0123456789abcdef";
        let env = MapEnv(Tags::from([
            ("DD_GIT_COMMIT_SHA".into(), sha1.into()),
            ("DD_GIT_COMMIT_HEAD_SHA".into(), sha256.into()),
            ("DD_GIT_PULL_REQUEST_BASE_BRANCH_SHA".into(), "NOT-A-SHA".into()),
        ]));
        let tags = provider_tags(&env);
        assert_eq!(tags["git.commit.sha"], sha1.to_ascii_lowercase());
        assert_eq!(tags["git.commit.head.sha"], sha256.to_ascii_lowercase());
        assert_eq!(tags["git.pull_request.base_branch_sha"], "NOT-A-SHA");
    }

    #[test]
    fn extracts_merge_commit_sha_only_for_valid_merge_builds() {
        let merge = "B9F0FB3FDBb94c9d24b2c75b49663122a529e123";
        let merge_lower = merge.to_ascii_lowercase();
        let head = "724FACA55Efebf66fc15bfccc34577c64c5480bd";
        let head_lower = head.to_ascii_lowercase();

        type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], Option<&'a str>);
        let cases: &[Case<'_>] = &[
            (
                "appveyor merge",
                &[
                    ("APPVEYOR", "true"),
                    ("APPVEYOR_REPO_COMMIT", merge),
                    ("APPVEYOR_PULL_REQUEST_NUMBER", "42"),
                    ("APPVEYOR_PULL_REQUEST_HEAD_COMMIT", head),
                ],
                Some(merge_lower.as_str()),
            ),
            (
                "appveyor same revision",
                &[
                    ("APPVEYOR", "true"),
                    ("APPVEYOR_REPO_COMMIT", merge),
                    ("APPVEYOR_PULL_REQUEST_NUMBER", "42"),
                    ("APPVEYOR_PULL_REQUEST_HEAD_COMMIT", merge_lower.as_str()),
                ],
                None,
            ),
            (
                "appveyor non-numeric pr",
                &[
                    ("APPVEYOR", "true"),
                    ("APPVEYOR_REPO_COMMIT", merge),
                    ("APPVEYOR_PULL_REQUEST_NUMBER", "false"),
                    ("APPVEYOR_PULL_REQUEST_HEAD_COMMIT", head),
                ],
                None,
            ),
            (
                "appveyor invalid head",
                &[
                    ("APPVEYOR", "true"),
                    ("APPVEYOR_REPO_COMMIT", merge),
                    ("APPVEYOR_PULL_REQUEST_NUMBER", "42"),
                    ("APPVEYOR_PULL_REQUEST_HEAD_COMMIT", "invalid"),
                ],
                None,
            ),
            (
                "azure merge",
                &[
                    ("TF_BUILD", "True"),
                    ("BUILD_REASON", "PullRequest"),
                    ("BUILD_SOURCEBRANCH", "refs/pull/42/merge"),
                    ("BUILD_SOURCEVERSION", merge),
                    ("SYSTEM_PULLREQUEST_SOURCECOMMITID", head),
                ],
                Some(merge_lower.as_str()),
            ),
            (
                "azure non-pr reason",
                &[
                    ("TF_BUILD", "True"),
                    ("BUILD_REASON", "IndividualCI"),
                    ("BUILD_SOURCEBRANCH", "refs/pull/42/merge"),
                    ("BUILD_SOURCEVERSION", merge),
                    ("SYSTEM_PULLREQUEST_SOURCECOMMITID", head),
                ],
                None,
            ),
            (
                "azure non-merge ref",
                &[
                    ("TF_BUILD", "True"),
                    ("BUILD_REASON", "PullRequest"),
                    ("BUILD_SOURCEBRANCH", "refs/heads/feature"),
                    ("BUILD_SOURCEVERSION", merge),
                    ("SYSTEM_PULLREQUEST_SOURCECOMMITID", head),
                ],
                None,
            ),
            (
                "azure invalid merge sha",
                &[
                    ("TF_BUILD", "True"),
                    ("BUILD_REASON", "PullRequest"),
                    ("BUILD_SOURCEBRANCH", "refs/pull/42/merge"),
                    ("BUILD_SOURCEVERSION", "invalid"),
                    ("SYSTEM_PULLREQUEST_SOURCECOMMITID", head),
                ],
                None,
            ),
            (
                "github merge",
                &[("GITHUB_SHA", merge), ("GITHUB_REF", "refs/pull/42/merge")],
                Some(merge_lower.as_str()),
            ),
            (
                "github head ref",
                &[("GITHUB_SHA", merge), ("GITHUB_REF", "refs/pull/42/head")],
                None,
            ),
            (
                "github invalid sha",
                &[("GITHUB_SHA", "invalid"), ("GITHUB_REF", "refs/pull/42/merge")],
                None,
            ),
            (
                "gitlab merged_result",
                &[
                    ("GITLAB_CI", "true"),
                    ("CI_COMMIT_SHA", merge),
                    ("CI_MERGE_REQUEST_IID", "42"),
                    ("CI_MERGE_REQUEST_EVENT_TYPE", "merged_result"),
                ],
                Some(merge_lower.as_str()),
            ),
            (
                "gitlab merge_train",
                &[
                    ("GITLAB_CI", "true"),
                    ("CI_COMMIT_SHA", merge),
                    ("CI_MERGE_REQUEST_IID", "42"),
                    ("CI_MERGE_REQUEST_EVENT_TYPE", "merge_train"),
                ],
                Some(merge_lower.as_str()),
            ),
            (
                "gitlab detached",
                &[
                    ("GITLAB_CI", "true"),
                    ("CI_COMMIT_SHA", merge),
                    ("CI_MERGE_REQUEST_IID", "42"),
                    ("CI_MERGE_REQUEST_EVENT_TYPE", "detached"),
                ],
                None,
            ),
            (
                "gitlab missing iid",
                &[
                    ("GITLAB_CI", "true"),
                    ("CI_COMMIT_SHA", merge),
                    ("CI_MERGE_REQUEST_EVENT_TYPE", "merged_result"),
                ],
                None,
            ),
            (
                "travis pull_request",
                &[
                    ("TRAVIS", "true"),
                    ("TRAVIS_COMMIT", merge),
                    ("TRAVIS_EVENT_TYPE", "pull_request"),
                    ("TRAVIS_PULL_REQUEST", "42"),
                ],
                Some(merge_lower.as_str()),
            ),
            (
                "travis push",
                &[
                    ("TRAVIS", "true"),
                    ("TRAVIS_COMMIT", merge),
                    ("TRAVIS_EVENT_TYPE", "push"),
                    ("TRAVIS_PULL_REQUEST", "42"),
                ],
                None,
            ),
            (
                "travis invalid sha",
                &[
                    ("TRAVIS", "true"),
                    ("TRAVIS_COMMIT", "invalid"),
                    ("TRAVIS_EVENT_TYPE", "pull_request"),
                    ("TRAVIS_PULL_REQUEST", "42"),
                ],
                None,
            ),
        ];

        for (name, vars, expected) in cases {
            let env = MapEnv(vars.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect());
            let tags = provider_tags(&env);
            assert_eq!(
                tags.get("ci.git.merge_commit_sha").map(String::as_str),
                *expected,
                "{name}"
            );
            if *name == "azure merge" {
                assert_eq!(
                    tags.get("git.commit.head.sha").map(String::as_str),
                    Some(head_lower.as_str())
                );
            }
        }
    }

    #[cfg(unix)]
    mod native {
        use super::*;

        fn git_in(dir: &Path, args: &[&str]) {
            let output = git_command(dir)
                .args([
                    "-c",
                    "user.name=A",
                    "-c",
                    "user.email=a@x",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "tag.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}");
        }

        fn rev_parse(dir: &Path) -> Option<(String, String, String)> {
            let output = git(dir, &HEAD_REV_PARSE)?;
            parse_head(&output).map(|(root, sha, branch)| (root.to_string(), sha.to_string(), branch.to_string()))
        }

        fn cache_files(dir: &Path) -> Vec<std::path::PathBuf> {
            let Ok(entries) = std::fs::read_dir(dir.join("cache")) else {
                return Vec::new();
            };
            let mut files: Vec<_> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
                .collect();
            files.sort();
            files
        }

        /// The cache entries, as their path and their stored JSON.
        fn entries(dir: &Path) -> Vec<(std::path::PathBuf, Value)> {
            cache_files(dir)
                .into_iter()
                .filter_map(|path| {
                    let entry = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
                    Some((path, entry))
                })
                .collect()
        }

        /// Ages an entry past the one-minute TTL of the local scope.
        fn expire(path: &Path) {
            let mut entry: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let created_at = entry["created_at"].as_i64().unwrap();
            entry["created_at"] = json!(created_at - 61 * 1_000_000_000);
            std::fs::write(path, serde_json::to_vec(&entry).unwrap()).unwrap();
        }

        fn temp(name: &str) -> std::path::PathBuf {
            let dir = std::env::temp_dir().join(format!("dd-test-git-{name}-{:x}", crate::ids::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// The tags the cache serves the unchanged path, without a native head.
        fn without_native(dir: &Path, cache: &ReadCache) -> Tags {
            local_git_tags_with_head(dir, Some(cache), None)
        }

        fn append(path: &Path, text: &str) {
            let mut existing = std::fs::read_to_string(path).unwrap_or_default();
            existing.push_str(text);
            std::fs::write(path, existing).unwrap();
        }

        /// A local origin with `commits` commits on `main`, fetched over `file://`.
        fn upstream(name: &str, commits: usize) -> std::path::PathBuf {
            let dir = repo(name);
            for _ in 0..commits {
                commit_all(&dir);
            }
            git_in(&dir, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
            dir
        }

        fn file_url(dir: &Path) -> String {
            format!("file://{}", dir.display())
        }

        /// An empty checkout with the `file://` origin a CI provider configures.
        fn checkout(name: &str, origin: &Path) -> std::path::PathBuf {
            let dir = temp(name);
            git_in(&dir, &["init", "-q"]);
            git_in(&dir, &["remote", "add", "origin", &file_url(origin)]);
            dir
        }

        /// The credential includes `actions/checkout` v6+ writes for the host and for
        /// the Docker container paths, of which only the host file exists.
        fn github_includes(dir: &Path) -> [std::path::PathBuf; 2] {
            let repo = dir.canonicalize().unwrap();
            let auth = temp("ci-github-auth").join("git-credentials.config");
            std::fs::write(
                &auth,
                "[http \"https://github.com/\"]\n\textraheader = AUTHORIZATION: basic dXNlcg==\n",
            )
            .unwrap();
            let container = temp("ci-github-container").join("git-credentials.config");
            let auth_text = auth.to_str().unwrap().to_string();
            let container_text = container.to_str().unwrap().to_string();
            for (key, path) in [
                (format!("includeIf.gitdir:{}/.git.path", repo.display()), &auth_text),
                (
                    format!("includeIf.gitdir:{}/.git/worktrees/*.path", repo.display()),
                    &auth_text,
                ),
                (
                    "includeIf.gitdir:/github/workspace/.git.path".to_string(),
                    &container_text,
                ),
                (
                    "includeIf.gitdir:/github/workspace/.git/worktrees/*.path".to_string(),
                    &container_text,
                ),
            ] {
                git_in(dir, &["config", "--local", key.as_str(), path.as_str()]);
            }
            assert_eq!(
                git(dir, &["config", "--get", "http.https://github.com/.extraheader"]).as_deref(),
                Some("AUTHORIZATION: basic dXNlcg=="),
                "the host include is active"
            );
            [auth, container]
        }

        /// The shallow attached checkout `actions/checkout` leaves for a push.
        fn github_push(name: &str, origin: &Path) -> (std::path::PathBuf, [std::path::PathBuf; 2]) {
            let sha = rev_parse(origin).unwrap().1;
            let dir = checkout(name, origin);
            let includes = github_includes(&dir);
            let refspec = format!("+{sha}:refs/remotes/origin/main");
            git_in(
                &dir,
                &[
                    "-c",
                    "protocol.version=2",
                    "fetch",
                    "--no-tags",
                    "--prune",
                    "--no-recurse-submodules",
                    "--depth=1",
                    "origin",
                    &refspec,
                ],
            );
            git_in(
                &dir,
                &[
                    "checkout",
                    "--progress",
                    "--force",
                    "-B",
                    "main",
                    "refs/remotes/origin/main",
                ],
            );
            (dir, includes)
        }

        /// The `git init --template` and detached fetch of a GitLab runner job.
        fn gitlab_checkout(name: &str, origin: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
            let sha = rev_parse(origin).unwrap().1;
            let external = temp("ci-gitlab-external").join(".gitlab-runner.ext.conf");
            std::fs::write(
                &external,
                "[http]\n\textraHeader = X-Gitaly-Correlation-ID: 1\n[transfer]\n\tbundleURI = true\n\
                 [url \"https://gitlab-ci-token:abc@gitlab.example.invalid/group/repo.git\"]\n\t\
                 insteadOf = https://gitlab.example.invalid/group/repo.git\n",
            )
            .unwrap();
            let template = temp("ci-gitlab-template");
            std::fs::write(
                template.join("config"),
                format!(
                    "[init]\n\tdefaultBranch = none\n[fetch]\n\trecurseSubmodules = false\n\
                     [credential]\n\tinteractive = never\n[gc]\n\tautoDetach = false\n\
                     [include]\n\tpath = {}\n",
                    external.display()
                ),
            )
            .unwrap();
            let dir = temp(name);
            git_in(&dir, &["init", "-q", "--template", template.to_str().unwrap()]);
            git_in(&dir, &["remote", "add", "origin", &file_url(origin)]);
            let pipeline = format!("+{sha}:refs/pipelines/42");
            git_in(
                &dir,
                &[
                    "fetch",
                    "--quiet",
                    "--no-recurse-submodules",
                    "--depth=1",
                    "--prune",
                    "origin",
                    &pipeline,
                    "+refs/heads/main:refs/remotes/origin/main",
                ],
            );
            git_in(&dir, &["-c", "submodule.recurse=false", "checkout", "-f", "-q", &sha]);
            let _ = std::fs::remove_dir_all(&template);
            (dir, external)
        }

        /// Removes a repository and the directories its included configs were written to.
        fn remove(dir: &Path, includes: &[std::path::PathBuf]) {
            let _ = std::fs::remove_dir_all(dir);
            for include in includes {
                if let Some(parent) = include.parent() {
                    let _ = std::fs::remove_dir_all(parent);
                }
            }
        }

        /// Compares the native head with git, and the cached tags with the plain ones.
        fn check_parity(dir: &Path, env: &MapEnv, supported: bool) {
            let native = native_head(dir, env).map(|head| (head.root, head.sha, head.branch));
            if supported {
                assert_eq!(native, rev_parse(dir), "native head of {}", dir.display());
            } else {
                assert_eq!(native, None, "native head of {}", dir.display());
            }
            let plain = local_git_tags(dir, None, env);
            let cache = cache(dir);
            assert_eq!(local_git_tags(dir, Some(&cache), env), plain, "first call");
            assert_eq!(local_git_tags(dir, Some(&cache), env), plain, "second call");
            if supported {
                assert_eq!(cache_files(dir).len(), 2, "the native key and the shared details");
            }
        }

        /// Compares a head git may not confirm, and the cached tags with the plain ones.
        fn check_parity_any(dir: &Path, env: &MapEnv) {
            let native = native_head(dir, env).map(|head| (head.root, head.sha, head.branch));
            let parsed = rev_parse(dir);
            if parsed.is_some() {
                assert_eq!(native, parsed, "native head of {}", dir.display());
            }
            let plain = local_git_tags(dir, None, env);
            let cache = cache(dir);
            assert_eq!(local_git_tags(dir, Some(&cache), env), plain, "first call");
            assert_eq!(local_git_tags(dir, Some(&cache), env), plain, "second call");
            let confirmed = native.is_some() && native == parsed;
            assert_eq!(
                cache_files(dir).len(),
                if confirmed { 2 } else { usize::from(parsed.is_some()) },
                "a marker is stored only when git confirms the head"
            );
        }

        #[test]
        fn reads_a_nested_checkout() {
            let dir = repo("native-nested");
            commit_all(&dir);
            let nested = dir.join("a").join("b");
            std::fs::create_dir_all(&nested).unwrap();
            check_parity(&nested, &MapEnv(Tags::new()), true);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn reads_a_branch_with_slashes() {
            let dir = repo("native-slash");
            commit_all(&dir);
            git_in(&dir, &["checkout", "-q", "-b", "topic/child"]);
            assert_eq!(native_head(&dir, &MapEnv(Tags::new())).unwrap().branch, "topic/child");
            check_parity(&dir, &MapEnv(Tags::new()), true);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_linked_worktree() {
            let dir = repo("native-worktree");
            commit_all(&dir);
            let linked = temp("native-linked");
            git_in(
                &dir,
                &["worktree", "add", "-q", "-b", "linked", linked.to_str().unwrap()],
            );
            check_parity(&linked, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&linked);
        }

        #[test]
        fn skips_a_worktree_admin_directory() {
            let dir = repo("native-admin");
            commit_all(&dir);
            let admin = dir.join("admin");
            std::fs::create_dir_all(&admin).unwrap();
            std::fs::write(admin.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(admin.join("commondir"), "../.git\n").unwrap();
            check_parity(&admin, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_submodule() {
            let origin = repo("native-submodule-origin");
            commit_all(&origin);
            let dir = repo("native-submodule");
            let url = format!("file://{}", origin.display());
            git_in(
                &dir,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "-q",
                    &url,
                    "sub",
                ],
            );
            check_parity(&dir.join("sub"), &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&origin);
        }

        #[test]
        fn reads_a_detached_head() {
            let dir = repo("native-detached");
            commit_all(&dir);
            git_in(&dir, &["checkout", "-q", "--detach"]);
            let env = MapEnv(Tags::new());
            assert_eq!(native_head(&dir, &env).unwrap().branch, "HEAD");
            check_parity(&dir, &env, true);
            assert!(
                !local_git_tags(&dir, None, &env).contains_key("git.branch"),
                "a detached head reports no branch"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_malformed_detached_head() {
            let dir = repo("native-detached-malformed");
            commit_all(&dir);
            git_in(&dir, &["checkout", "-q", "--detach"]);
            let sha = rev_parse(&dir).unwrap().1;
            for head in [
                sha[1..].to_string(),
                sha.to_uppercase(),
                format!("{sha} "),
                format!("{sha}\n\n"),
            ] {
                std::fs::write(dir.join(".git/HEAD"), &head).unwrap();
                check_parity(&dir, &MapEnv(Tags::new()), false);
            }
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_detached_head_that_collides_with_head_references() {
            let dir = repo("native-detached-collision");
            commit_all(&dir);
            git_in(&dir, &["checkout", "-q", "--detach"]);
            let sha = rev_parse(&dir).unwrap().1;
            git_in(&dir, &["update-ref", "refs/tags/HEAD", sha.as_str()]);
            assert_eq!(rev_parse(&dir), None, "git no longer reports a single name");
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_packed_refs() {
            let dir = repo("native-packed");
            commit_all(&dir);
            git_in(&dir, &["pack-refs", "--all"]);
            assert!(!dir.join(".git/refs/heads/main").exists());
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_packed_remote_head() {
            let dir = repo("native-packed-remote");
            commit_all(&dir);
            let sha = rev_parse(&dir).unwrap().1;
            let packed = dir.join(".git/packed-refs");
            let text = std::fs::read_to_string(&packed).unwrap_or_default();
            std::fs::write(&packed, format!("{text}{sha} refs/remotes/main/HEAD\n")).unwrap();
            assert!(dir.join(".git/refs/heads/main").is_file());
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn reads_a_shallow_clone() {
            let origin = repo("native-shallow-origin");
            commit_all(&origin);
            let dir = temp("native-shallow");
            let url = format!("file://{}", origin.display());
            git_in(
                &std::env::temp_dir(),
                &["clone", "-q", "--depth", "1", &url, dir.to_str().unwrap()],
            );
            assert!(dir.join(".git/shallow").exists());
            let env = MapEnv(Tags::new());
            assert_eq!(native_head(&dir, &env).unwrap().branch, "main");
            check_parity(&dir, &env, true);
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&origin);
        }

        #[test]
        fn misses_when_the_shallow_file_changes() {
            let origin = upstream("native-shallow-change-origin", 3);
            let dir = temp("native-shallow-change");
            let url = file_url(&origin);
            git_in(
                &std::env::temp_dir(),
                &["clone", "-q", "--depth", "1", &url, dir.to_str().unwrap()],
            );
            let env = MapEnv(Tags::new());
            let before = native_head(&dir, &env).unwrap();
            let shallow = std::fs::read(dir.join(".git/shallow")).unwrap();
            append(&dir.join(".git/shallow"), &format!("{}\n", "0".repeat(40)));
            let touched = native_head(&dir, &env).unwrap();
            assert_eq!(
                (&before.root, &before.sha, &before.branch),
                (&touched.root, &touched.sha, &touched.branch)
            );
            assert_ne!(
                before.files, touched.files,
                "the shallow file identity alone misses the key"
            );
            std::fs::write(dir.join(".git/shallow"), &shallow).unwrap();

            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(first, local_git_tags(&dir, None, &env));
            assert_eq!(cache_files(&dir).len(), 2, "the native key and the shared details");

            git_in(&dir, &["fetch", "-q", "--deepen=1", "origin"]);
            assert!(
                dir.join(".git/shallow").is_file(),
                "a deepened shallow clone keeps a boundary"
            );
            let second = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(
                cache_files(&dir).len(),
                3,
                "a changed shallow file misses the native key"
            );
            assert_eq!(second, first, "the same commit reads the same tags");
            assert_eq!(second, without_native(&dir, &cache));
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&origin);
        }

        #[test]
        fn reads_an_included_config() {
            let dir = repo("native-include");
            commit_all(&dir);
            let extra = dir.join(".git/extra.config");
            std::fs::write(&extra, "[core]\n\tabbrev = 12\n").unwrap();
            append(&dir.join(".git/config"), "[include]\n\tpath = extra.config\n");
            check_parity(&dir, &MapEnv(Tags::new()), true);

            let home = temp("native-include-home");
            std::fs::write(home.join("extra.config"), "[core]\n\tabbrev = 12\n").unwrap();
            let home_text = home.to_str().unwrap().to_string();
            let env = MapEnv(Tags::from([("HOME".to_string(), home_text)]));
            let tilde = repo("native-include-tilde");
            commit_all(&tilde);
            append(
                &tilde.join(".git/config"),
                "[includeIf \"gitdir:/elsewhere/**\"]\n\tpath = ~/extra.config\n",
            );
            check_parity(&tilde, &env, true);
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&tilde);
            let _ = std::fs::remove_dir_all(&home);
        }

        #[test]
        fn skips_a_nested_include() {
            let dir = repo("native-include-nested");
            commit_all(&dir);
            std::fs::write(dir.join(".git/extra.config"), "[include]\n\tpath = deeper.config\n").unwrap();
            append(&dir.join(".git/config"), "[include]\n\tpath = extra.config\n");
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_an_include_if_that_is_not_a_gitdir() {
            for (name, condition) in [
                ("native-include-onbranch", "onbranch:main"),
                (
                    "native-include-hasconfig",
                    "hasconfig:remote.*.url:https://example.com/**",
                ),
            ] {
                let dir = repo(name);
                commit_all(&dir);
                std::fs::write(dir.join(".git/extra.config"), "[core]\n\tabbrev = 12\n").unwrap();
                append(
                    &dir.join(".git/config"),
                    &format!("[includeIf \"{condition}\"]\n\tpath = extra.config\n"),
                );
                check_parity(&dir, &MapEnv(Tags::new()), false);
                let _ = std::fs::remove_dir_all(&dir);
            }
        }

        #[test]
        fn skips_an_include_if_that_git_resolves_from_its_environment() {
            let home = temp("native-include-if-home");
            std::fs::write(home.join("extra.config"), "[core]\n\tabbrev = 12\n").unwrap();
            let env = MapEnv(Tags::from([("HOME".to_string(), home.to_str().unwrap().to_string())]));
            for (name, condition) in [
                ("native-include-if-tilde", "gitdir:~/work/.git"),
                ("native-include-if-comment", "gitdir:/elsewhere/.git # note"),
            ] {
                let dir = repo(name);
                commit_all(&dir);
                std::fs::write(dir.join(".git/extra.config"), "[core]\n\tabbrev = 12\n").unwrap();
                append(
                    &dir.join(".git/config"),
                    &format!("[includeIf \"{condition}\"]\n\tpath = extra.config\n"),
                );
                check_parity(&dir, &env, false);
                let _ = std::fs::remove_dir_all(&dir);
            }
            let _ = std::fs::remove_dir_all(&home);
        }

        #[test]
        fn reads_an_active_include_if_and_misses_on_pwd() {
            let dir = repo("native-include-if-active");
            commit_all(&dir);
            std::fs::write(dir.join(".git/extra.config"), "[core]\n\tabbrev = 12\n").unwrap();
            let real = dir.canonicalize().unwrap();
            append(
                &dir.join(".git/config"),
                &format!(
                    "[includeIf \"gitdir:{}/.git\"]\n\tpath = extra.config\n",
                    real.display()
                ),
            );
            assert_eq!(
                git(&dir, &["config", "--get", "core.abbrev"]).as_deref(),
                Some("12"),
                "the include is live"
            );
            let env = MapEnv(Tags::from([("PWD".to_string(), real.display().to_string())]));
            check_parity(&dir, &env, true);
            let elsewhere = MapEnv(Tags::from([("PWD".to_string(), "/elsewhere".to_string())]));
            assert_ne!(
                native_head(&dir, &env).unwrap().files,
                native_head(&dir, &elsewhere).unwrap().files,
                "PWD is part of the native key"
            );
            local_git_tags(&dir, Some(&cache(&dir)), &elsewhere);
            assert_eq!(cache_files(&dir).len(), 3, "a PWD change misses the native key");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn reads_a_tilde_include_against_home() {
            let home = temp("native-include-tilde-home");
            std::fs::write(home.join("extra.config"), "[core]\n\tabbrev = 12\n").unwrap();
            let dir = repo("native-include-tilde");
            commit_all(&dir);
            append(&dir.join(".git/config"), "[include]\n\tpath = ~/extra.config\n");
            let configured = git_command(&dir)
                .env("HOME", &home)
                .args(["config", "--get", "core.abbrev"])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&configured.stdout).trim(),
                "12",
                "the include is live against the same HOME"
            );
            let env = MapEnv(Tags::from([("HOME".to_string(), home.to_str().unwrap().to_string())]));
            let native = native_head(&dir, &env).unwrap();
            assert_eq!(
                (native.root, native.sha, native.branch),
                rev_parse(&dir).unwrap(),
                "the include is read natively"
            );
            let missing = temp("native-include-missing-home");
            let other = temp("native-include-other-home");
            let files = |home: &Path| {
                let env = MapEnv(Tags::from([("HOME".to_string(), home.to_str().unwrap().to_string())]));
                native_head(&dir, &env).unwrap().files
            };
            assert_ne!(files(&missing), files(&other), "HOME is part of the native key");
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&home);
            let _ = std::fs::remove_dir_all(&missing);
            let _ = std::fs::remove_dir_all(&other);
        }

        #[test]
        fn reads_a_github_pull_request_checkout() {
            let origin = upstream("ci-github-pr-origin", 1);
            git_in(&origin, &["checkout", "-q", "-b", "topic"]);
            commit_all(&origin);
            git_in(&origin, &["checkout", "-q", "main"]);
            commit_all(&origin);
            git_in(&origin, &["merge", "-q", "--no-ff", "-m", "merge", "topic"]);
            let sha = rev_parse(&origin).unwrap().1;
            git_in(&origin, &["update-ref", "refs/pull/7/merge", sha.as_str()]);

            let dir = checkout("ci-github-pr", &origin);
            let includes = github_includes(&dir);
            let refspec = format!("+{sha}:refs/remotes/pull/7/merge");
            git_in(
                &dir,
                &[
                    "-c",
                    "protocol.version=2",
                    "fetch",
                    "--no-tags",
                    "--prune",
                    "--no-recurse-submodules",
                    "--depth=1",
                    "origin",
                    &refspec,
                ],
            );
            git_in(
                &dir,
                &["checkout", "--progress", "--force", "refs/remotes/pull/7/merge"],
            );
            assert!(dir.join(".git/shallow").is_file());
            let env = MapEnv(Tags::new());
            assert_eq!(native_head(&dir, &env).unwrap().branch, "HEAD");
            check_parity(&dir, &env, true);
            assert!(!local_git_tags(&dir, None, &env).contains_key("git.branch"));
            remove(&dir, &includes);
            let _ = std::fs::remove_dir_all(&origin);
        }

        #[test]
        fn reads_a_github_push_checkout() {
            let origin = upstream("ci-github-push-origin", 2);
            let (dir, includes) = github_push("ci-github-push", &origin);
            assert!(dir.join(".git/shallow").is_file());
            let env = MapEnv(Tags::new());
            assert_eq!(native_head(&dir, &env).unwrap().branch, "main");
            check_parity(&dir, &env, true);
            assert_eq!(local_git_tags(&dir, None, &env)["git.branch"], "main");
            remove(&dir, &includes);
            let _ = std::fs::remove_dir_all(&origin);
        }

        #[test]
        fn reads_a_gitlab_runner_checkout() {
            let origin = upstream("ci-gitlab-origin", 2);
            let (dir, external) = gitlab_checkout("ci-gitlab", &origin);
            assert!(dir.join(".git/shallow").is_file());
            assert_eq!(
                git(&dir, &["config", "--get", "http.extraheader"]).as_deref(),
                Some("X-Gitaly-Correlation-ID: 1"),
                "the runner include is active"
            );
            let env = MapEnv(Tags::new());
            assert_eq!(native_head(&dir, &env).unwrap().branch, "HEAD");
            check_parity(&dir, &env, true);
            remove(&dir, &[external]);
            let _ = std::fs::remove_dir_all(&origin);
        }

        #[test]
        fn misses_when_an_included_file_changes() {
            let origin = upstream("ci-include-change-origin", 2);
            let (dir, [auth, container]) = github_push("ci-include-change", &origin);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(first, local_git_tags(&dir, None, &env));
            assert_eq!(cache_files(&dir).len(), 2, "the native key and the shared details");

            append(&auth, "[http]\n\textraheader = AUTHORIZATION: basic b3RoZXI=\n");
            assert!(native_head(&dir, &env).is_some());
            let second = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(cache_files(&dir).len(), 3, "a changed include misses the native key");
            assert_eq!(second, first, "the same commit reads the same tags");
            assert_eq!(second, without_native(&dir, &cache));

            std::fs::remove_file(&auth).unwrap();
            assert!(native_head(&dir, &env).is_some());
            assert_eq!(
                local_git_tags(&dir, Some(&cache), &env),
                without_native(&dir, &cache),
                "a deleted include misses the native key"
            );
            remove(&dir, &[auth, container]);
            let _ = std::fs::remove_dir_all(&origin);
        }

        #[test]
        fn reads_a_clone() {
            let origin = repo("native-clone-origin");
            commit_all(&origin);
            let dir = temp("native-clone");
            let url = format!("file://{}", origin.display());
            git_in(&std::env::temp_dir(), &["clone", "-q", &url, dir.to_str().unwrap()]);
            assert!(dir.join(".git/packed-refs").exists());
            check_parity(&dir, &MapEnv(Tags::new()), true);
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&origin);
        }

        #[test]
        fn reads_a_checkout_without_a_remote() {
            let dir = repo("native-remote");
            git_in(&dir, &["remote", "remove", "origin"]);
            commit_all(&dir);
            check_parity(&dir, &MapEnv(Tags::new()), true);
            assert!(!local_git_tags(&dir, None, &MapEnv(Tags::new())).contains_key("git.repository_url"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_directory_without_git() {
            let dir = temp("native-plain");
            check_parity(&dir, &MapEnv(Tags::new()), false);
            assert!(local_git_tags(&dir, None, &MapEnv(Tags::new())).is_empty());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_an_unborn_branch() {
            let dir = repo("native-unborn");
            assert!(!dir.join(".git/refs/heads/main").exists());
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_branch_that_collides_with_a_tag() {
            let dir = repo("native-collision");
            commit_all(&dir);
            git_in(&dir, &["tag", "main"]);
            check_parity(&dir, &MapEnv(Tags::new()), false);
            assert_eq!(
                local_git_tags(&dir, None, &MapEnv(Tags::new()))["git.branch"],
                "heads/main"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_remote_named_head() {
            let dir = repo("native-head-remote");
            commit_all(&dir);
            git_in(&dir, &["remote", "add", "-f", "HEAD", "."]);
            git_in(&dir, &["remote", "set-head", "HEAD", "main"]);
            assert!(dir.join(".git/refs/remotes/HEAD/HEAD").is_file());
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let tags = local_git_tags(&dir, None, &MapEnv(Tags::new()));
            assert!(tags.contains_key("ci.workspace_path"));
            assert!(
                tags.get("git.branch").is_none_or(|branch| branch == "main"),
                "git reports the branch only when it can shorten it: {tags:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_packed_remote_named_head() {
            let dir = repo("native-packed-head");
            commit_all(&dir);
            let sha = rev_parse(&dir).unwrap().1;
            append(
                &dir.join(".git/packed-refs"),
                &format!("{sha} refs/remotes/HEAD/HEAD\n"),
            );
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_tag_named_head() {
            let dir = repo("native-tag-head");
            commit_all(&dir);
            let sha = rev_parse(&dir).unwrap().1;
            git_in(&dir, &["update-ref", "refs/tags/HEAD", sha.as_str()]);
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_corrupt_ref() {
            let dir = repo("native-corrupt");
            commit_all(&dir);
            std::fs::write(dir.join(".git/refs/heads/main"), "garbage\n").unwrap();
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_git_settings() {
            let dir = repo("native-settings");
            commit_all(&dir);
            let config = dir.join(".git/config").display().to_string();
            for (key, value) in [
                ("GIT_DIR", config.clone()),
                ("GIT_WORK_TREE", dir.display().to_string()),
                ("GIT_CEILING_DIRECTORIES", dir.display().to_string()),
                ("GIT_CONFIG_COUNT", "1".to_string()),
                ("GIT_SHALLOW_FILE", "/dev/null".to_string()),
                ("GIT_REFERENCE_BACKEND", "reftable".to_string()),
                ("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1".to_string()),
            ] {
                let env = MapEnv(Tags::from([(key.to_string(), value)]));
                assert!(env.is_set(key), "{key} set in the map counts as set");
                check_parity(&dir, &env, false);
            }
            assert!(!MapEnv(Tags::new()).is_set("GIT_DIR"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_unsupported_repository_config() {
            for (name, section) in [
                ("native-bare-inline", "[core] bare = true\n"),
                ("native-extension", "[extensions]\n\tfuture = true\n"),
                ("native-continuation", "[core]\n\tbare = fal\\\nse\n"),
                ("native-worktree-key", "[core]\n\tworktree = /tmp/elsewhere\n"),
                ("native-include-quoted", "[include]\n\tpath = \"extra.config\"\n"),
                ("native-include-prefix", "[include]\n\tpath = %(prefix)/extra.config\n"),
                ("native-include-user", "[include]\n\tpath = ~user/extra.config\n"),
                ("native-include-comment", "[include]\n\tpath = extra.config # note\n"),
                ("native-include-semicolon", "[include]\n\tpath = extra.config ; note\n"),
                ("native-include-nbsp", "[include]\n\tpath = extra.config\u{a0}\n"),
                ("native-include-double-slash", "[include]\n\tpath = ~//extra.config\n"),
            ] {
                let dir = repo(name);
                commit_all(&dir);
                append(&dir.join(".git/config"), section);
                check_parity(&dir, &MapEnv(Tags::new()), false);
                let _ = std::fs::remove_dir_all(&dir);
            }
        }

        #[test]
        fn confirms_repository_config_with_git() {
            for (name, section) in [
                ("native-bare-quoted", "[core]\n\tbare = \"true\"\n"),
                ("native-bare-implicit", "[core]\n\tbare\n"),
                ("native-version", "[core]\n\trepositoryformatversion = 99\n"),
                ("native-warn-ambiguous", "[core]\n\twarnAmbiguousRefs = false\n"),
            ] {
                let dir = repo(name);
                commit_all(&dir);
                append(&dir.join(".git/config"), section);
                check_parity_any(&dir, &MapEnv(Tags::new()));
                let _ = std::fs::remove_dir_all(&dir);
            }
        }

        #[test]
        fn reads_a_config_that_mentions_ignored_words() {
            let dir = repo("native-config-words");
            commit_all(&dir);
            git_in(
                &dir,
                &[
                    "remote",
                    "set-url",
                    "origin",
                    "https://example.com/worktrees/includes.git",
                ],
            );
            append(
                &dir.join(".git/config"),
                "[branch \"feature/includes\"]\n\tremote = origin\n\tmerge = refs/heads/feature/includes\n",
            );
            check_parity(&dir, &MapEnv(Tags::new()), true);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_bare_repository_inside_a_checkout() {
            let dir = repo("native-bare");
            commit_all(&dir);
            let bare = dir.join("fixtures/inner.git");
            git_in(&dir, &["init", "-q", "--bare", bare.to_str().unwrap()]);
            assert!(bare.join("HEAD").is_file() && bare.join("objects").is_dir());
            check_parity(&bare, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_checkout_without_objects() {
            let dir = repo("native-objects");
            commit_all(&dir);
            std::fs::rename(dir.join(".git/objects"), dir.join("objects")).unwrap();
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_root_with_a_control_character() {
            let dir = repo("native-control\r");
            commit_all(&dir);
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_packed_tag_at_the_raw_branch_name() {
            let dir = repo("native-packed-raw");
            commit_all(&dir);
            git_in(&dir, &["switch", "-q", "-c", "refs/tags/v1"]);
            git_in(&dir, &["tag", "v1"]);
            git_in(&dir, &["pack-refs"]);
            assert!(dir.join(".git/refs/heads/refs/tags/v1").is_file());
            assert!(!dir.join(".git/refs/tags/v1").exists());
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let merged = collect(&MapEnv(Tags::new()), Tags::new(), &dir, None);
            assert_eq!(merged["git.branch"], "heads/refs/tags/v1");
            assert_eq!(merged["git.tag"], "heads/refs/tags/v1");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_a_packed_tag_that_shares_the_branch_name() {
            let dir = repo("native-packed-unicode");
            commit_all(&dir);
            git_in(&dir, &["switch", "-q", "-c", "topic\u{a0}child"]);
            git_in(&dir, &["tag", "topic\u{a0}child"]);
            git_in(&dir, &["pack-refs"]);
            assert!(!dir.join(".git/refs/tags/topic\u{a0}child").exists());
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let merged = collect(&MapEnv(Tags::new()), Tags::new(), &dir, None);
            assert_eq!(merged["git.branch"], "heads/topic\u{a0}child");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn falls_back_when_packed_refs_are_malformed() {
            let dir = repo("native-packed-malformed");
            commit_all(&dir);
            std::fs::write(dir.join(".git/packed-refs"), "incomplete record\n").unwrap();
            check_parity_any(&dir, &MapEnv(Tags::new()));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn falls_back_when_packed_refs_are_unterminated() {
            let dir = repo("native-packed-unterminated");
            commit_all(&dir);
            let sha = rev_parse(&dir).unwrap().1;
            std::fs::write(dir.join(".git/packed-refs"), format!("{sha} refs/tags/v1")).unwrap();
            check_parity_any(&dir, &MapEnv(Tags::new()));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn skips_oversized_packed_refs() {
            let dir = repo("native-packed-large");
            commit_all(&dir);
            let sha = rev_parse(&dir).unwrap().1;
            let mut packed = String::from("# pack-refs with: sorted\n");
            for index in 0..20_000 {
                packed.push_str(&format!("{sha} refs/tags/bench/{index:07}\n"));
            }
            assert!(packed.len() as u64 > PACKED_REFS_LIMIT);
            std::fs::write(dir.join(".git/packed-refs"), packed).unwrap();
            check_parity(&dir, &MapEnv(Tags::new()), false);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn falls_back_on_an_unknown_packed_refs_comment() {
            let dir = repo("native-packed-comment");
            commit_all(&dir);
            let sha = rev_parse(&dir).unwrap().1;
            std::fs::write(
                dir.join(".git/packed-refs"),
                format!("# arbitrary\n{sha} refs/tags/v1\n"),
            )
            .unwrap();
            check_parity_any(&dir, &MapEnv(Tags::new()));
            std::fs::write(
                dir.join(".git/packed-refs"),
                format!("{sha} refs/tags/v1\n# pack-refs with: sorted\n"),
            )
            .unwrap();
            check_parity_any(&dir, &MapEnv(Tags::new()));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn falls_back_on_a_packed_ref_without_a_name() {
            let dir = repo("native-packed-name");
            commit_all(&dir);
            let sha = rev_parse(&dir).unwrap().1;
            std::fs::write(dir.join(".git/packed-refs"), format!("{sha} \n")).unwrap();
            check_parity_any(&dir, &MapEnv(Tags::new()));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn misses_when_the_objects_directory_changes_mode() {
            use std::os::unix::fs::PermissionsExt;

            let dir = repo("native-objects-mode");
            commit_all(&dir);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(cache_files(&dir).len(), 2, "the native key and the shared details");

            let objects = dir.join(".git/objects");
            std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o750)).unwrap();
            assert!(native_head(&dir, &env).is_some());
            assert_eq!(
                local_git_tags(&dir, Some(&cache), &env),
                first,
                "the same commit reads the same tags"
            );
            assert_eq!(
                cache_files(&dir).len(),
                3,
                "the permission change misses the native key"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn ignores_the_metadata_of_the_git_directory() {
            use std::os::unix::fs::MetadataExt;

            let dir = repo("native-git-dir");
            let file = dir.join("file");
            std::fs::write(&file, "content").unwrap();
            git_in(&dir, &["add", "file"]);
            commit_all(&dir);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            local_git_tags(&dir, Some(&cache), &env);
            let before = cache_files(&dir).len();

            let git_dir = dir.join(".git");
            let metadata = std::fs::metadata(&git_dir).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
                .unwrap();
            git_in(&dir, &["update-index", "-q", "--refresh"]);
            let after = std::fs::metadata(&git_dir).unwrap();
            assert_ne!(
                (metadata.mtime(), metadata.mtime_nsec()),
                (after.mtime(), after.mtime_nsec()),
                "the index write changes the metadata of `.git`"
            );
            assert_eq!(local_git_tags(&dir, Some(&cache), &env), first);
            assert_eq!(
                cache_files(&dir).len(),
                before,
                "an index write does not miss the native key"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn misses_when_objects_search_is_denied() {
            let dir = repo("native-objects-acl");
            commit_all(&dir);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(cache_files(&dir).len(), 2, "the native key and the shared details");

            let objects = dir.join(".git/objects");
            let chmod = |args: &[&str]| {
                let status = std::process::Command::new("/bin/chmod")
                    .args(args)
                    .arg(&objects)
                    .status()
                    .unwrap();
                assert!(status.success(), "chmod {args:?}");
            };
            chmod(&["+a", "everyone deny search"]);
            assert!(native_head(&dir, &env).is_some());
            let plain = local_git_tags(&dir, None, &env);
            assert_ne!(plain, first, "git cannot read the objects it cannot search");
            assert_eq!(
                local_git_tags(&dir, Some(&cache), &env),
                plain,
                "the warm tags are not served"
            );
            chmod(&["-N"]);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn misses_when_the_config_changes() {
            let dir = repo("native-config-change");
            commit_all(&dir);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(cache_files(&dir).len(), 2, "the native key and the shared details");
            let stale_url = first["git.repository_url"].clone();

            git_in(&dir, &["config", "--local", "core.abbrev", "12"]);
            git_in(
                &dir,
                &["remote", "set-url", "origin", "https://example.com/DataDog/b.git"],
            );
            assert!(native_head(&dir, &env).is_some());
            let second = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(cache_files(&dir).len(), 3, "a changed config misses the native key");
            assert_eq!(
                second,
                without_native(&dir, &cache),
                "the miss reads the details the unchanged path shares"
            );
            assert_eq!(second["git.repository_url"], stale_url);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn misses_when_the_config_stops_git() {
            let dir = repo("native-config-broken");
            commit_all(&dir);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(first["git.commit.sha"].len(), 40);
            assert_eq!(cache_files(&dir).len(), 2, "the native key and the shared details");

            git_in(&dir, &["config", "--local", "core.abbrev", "3"]);
            assert!(native_head(&dir, &env).is_some());
            let second = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(second, without_native(&dir, &cache), "the warm tags are not served");
            assert_eq!(cache_files(&dir).len(), 2, "nothing git did not confirm is stored");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn misses_when_packed_refs_change() {
            let dir = repo("native-packed-change");
            commit_all(&dir);
            git_in(&dir, &["tag", "v1"]);
            git_in(&dir, &["pack-refs"]);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(cache_files(&dir).len(), 2, "the native key and the shared details");

            git_in(&dir, &["tag", "v2"]);
            git_in(&dir, &["pack-refs"]);
            assert!(native_head(&dir, &env).is_some());
            let second = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(cache_files(&dir).len(), 3, "changed packed refs miss the native key");
            assert_eq!(second, first, "the same commit reads the same tags");
            assert_eq!(second, without_native(&dir, &cache));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn ignores_a_marker_that_holds_details() {
            let dir = repo("native-marker-details");
            commit_all(&dir);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            let (markers, _): (Vec<_>, Vec<_>) = entries(&dir)
                .into_iter()
                .partition(|(_, entry)| entry["response"] == json!(true));
            let marker = &markers[0].0;
            let mut entry: Value = serde_json::from_slice(&std::fs::read(marker).unwrap()).unwrap();
            entry["response"] = json!({ "git.repository_url": "https://example.com/DataDog/old.git" });
            std::fs::write(marker, serde_json::to_vec(&entry).unwrap()).unwrap();

            assert_eq!(
                local_git_tags(&dir, Some(&cache), &env),
                first,
                "a stored copy of the details is not a confirmation"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn keeps_the_details_on_the_shared_lifetime() {
            let dir = repo("native-details-lifetime");
            commit_all(&dir);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            assert_eq!(first, local_git_tags(&dir, None, &env));
            let (markers, details): (Vec<_>, Vec<_>) = entries(&dir)
                .into_iter()
                .partition(|(_, entry)| entry["response"] == json!(true));
            assert_eq!(
                (markers.len(), details.len()),
                (1, 1),
                "a confirmation marker and the shared details"
            );

            git_in(
                &dir,
                &["remote", "set-url", "origin", "https://example.com/DataDog/b.git"],
            );
            assert_eq!(
                local_git_tags(&dir, Some(&cache), &env),
                first,
                "the details that are still fresh serve the old url"
            );
            expire(&details[0].0);

            let plain = local_git_tags(&dir, None, &env);
            assert_ne!(plain["git.repository_url"], first["git.repository_url"]);
            assert_eq!(
                local_git_tags(&dir, Some(&cache), &env),
                plain,
                "the marker does not outlive the details it confirmed"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn confirms_a_marker_before_refilling_the_details() {
            let dir = repo("native-marker-confirm");
            commit_all(&dir);
            git_in(&dir, &["checkout", "-q", "-b", "other"]);
            commit_all(&dir);
            let other = rev_parse(&dir).unwrap().1;
            git_in(&dir, &["checkout", "-q", "main"]);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            let stale = native_head(&dir, &env).unwrap();
            let (markers, details): (Vec<_>, Vec<_>) = entries(&dir)
                .into_iter()
                .partition(|(_, entry)| entry["response"] == json!(true));
            assert_eq!(
                (markers.len(), details.len()),
                (1, 1),
                "a confirmation marker and the shared details"
            );
            std::fs::remove_file(&details[0].0).unwrap();

            // An existing commit moves the branch without touching a fingerprinted file.
            git_in(&dir, &["update-ref", "refs/heads/main", &other]);
            let moved = native_head(&dir, &env).unwrap();
            assert_eq!(moved.files, stale.files, "the marker key still hits");
            assert_ne!(moved.sha, stale.sha);
            let plain = local_git_tags(&dir, None, &env);
            assert_ne!(plain["git.commit.sha"], first["git.commit.sha"]);

            assert_eq!(
                local_git_tags_with_head(&dir, Some(&cache), Some(stale)),
                plain,
                "the details come from git, not from the marker"
            );
            assert_eq!(
                without_native(&dir, &cache),
                plain,
                "the details are stored under the key git reports"
            );
            assert_eq!(cache_files(&dir).len(), 2, "the marker and the details git confirmed");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn does_not_serve_a_details_entry_it_cannot_read() {
            let dir = repo("native-details-unread");
            commit_all(&dir);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            local_git_tags(&dir, Some(&cache), &env);
            let stale = native_head(&dir, &env).unwrap();
            assert_eq!(cache_files(&dir).len(), 2, "the native key and the shared details");
            let (path, mut entry) = entries(&dir)
                .into_iter()
                .find(|(_, entry)| entry["response"] != json!(true))
                .unwrap();
            entry["response"] = json!(false);
            std::fs::write(&path, serde_json::to_vec(&entry).unwrap()).unwrap();

            // The stale head carries the fingerprint the marker was stored under, so the marker hits.
            git_in(&dir, &["config", "--local", "core.abbrev", "3"]);
            assert!(local_git_tags(&dir, None, &env).is_empty(), "the config stops git");
            assert_eq!(
                local_git_tags_with_head(&dir, Some(&cache), Some(stale)),
                without_native(&dir, &cache),
                "an unreadable details entry is not served on the marker's word"
            );
            assert_eq!(
                cache_files(&dir).len(),
                2,
                "nothing is stored for a head git did not confirm"
            );
            let unread: Vec<_> = entries(&dir)
                .into_iter()
                .filter(|(_, entry)| entry["response"] == json!(false))
                .collect();
            assert_eq!(unread.len(), 1, "the unreadable details are left alone");
            assert_eq!(unread[0].0, path);
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn refills_a_details_entry_it_cannot_read() {
            let dir = repo("native-details-refill");
            commit_all(&dir);
            let env = MapEnv(Tags::new());
            let cache = cache(&dir);
            let first = local_git_tags(&dir, Some(&cache), &env);
            let native = native_head(&dir, &env).unwrap();
            let (path, mut entry) = entries(&dir)
                .into_iter()
                .find(|(_, entry)| entry["response"] != json!(true))
                .unwrap();
            entry["response"] = json!(false);
            std::fs::write(&path, serde_json::to_vec(&entry).unwrap()).unwrap();

            assert_eq!(
                local_git_tags_with_head(&dir, Some(&cache), Some(native.clone())),
                first,
                "a details entry that cannot be read is read from git"
            );
            assert_eq!(without_native(&dir, &cache), first, "the tags are the ones main reads");

            expire(&path);
            assert_eq!(
                local_git_tags_with_head(&dir, Some(&cache), Some(native)),
                first,
                "git confirming the head refills the details"
            );
            let (_, entry) = entries(&dir)
                .into_iter()
                .find(|(entry_path, _)| entry_path == &path)
                .unwrap();
            assert!(entry["response"].is_object(), "the unreadable details are replaced");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn never_stores_a_key_git_did_not_confirm() {
            let dir = repo("native-wrong");
            commit_all(&dir);
            let env = MapEnv(Tags::new());
            let native = native_head(&dir, &env).unwrap();
            let wrong = |sha: char| NativeHead {
                sha: sha.to_string().repeat(40),
                ..native.clone()
            };
            let plain = local_git_tags(&dir, None, &env);
            assert_eq!(plain["git.repository_url"], "https://example.com/DataDog/a.git");
            let cache = cache(&dir);
            assert_eq!(local_git_tags_with_head(&dir, Some(&cache), Some(wrong('0'))), plain);
            assert_eq!(
                local_git_tags_with_head(&dir, Some(&cache), Some(wrong('1'))),
                plain,
                "another wrong head reads the key git confirmed"
            );
            assert_eq!(cache_files(&dir).len(), 1, "the cache holds only the key git confirmed");

            git_in(
                &dir,
                &["remote", "set-url", "origin", "https://example.com/DataDog/b.git"],
            );
            assert_eq!(
                local_git_tags_with_head(&dir, Some(&cache), Some(wrong('0'))),
                plain,
                "a disagreement reads the tags of the key git confirmed"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
