// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::ids::new_id;
use crate::read_cache::ReadCache;
use crate::telemetry::{self, Telemetry};
use crate::transport::Transport;
use dd_test_core::protocol::TestProperties;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

const MAX_KNOWN_TESTS_PAGES: usize = 1000;

/// Repository and runtime identity shared by backend requests.
#[derive(Clone, Debug, Default)]
pub struct RequestContext {
    pub service: String,
    pub env: String,
    pub repository_url: String,
    pub branch: String,
    pub sha: String,
    pub commit_message: String,
    pub configurations: BTreeMap<String, String>,
    /// `DD_TAGS` entries named `test.configuration.<name>`, by name.
    pub custom_configurations: BTreeMap<String, String>,
}

impl RequestContext {
    fn configurations(&self) -> Value {
        let mut configurations = json!(self.configurations);
        if !self.custom_configurations.is_empty() {
            configurations["custom"] = json!(self.custom_configurations);
        }
        configurations
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub itr_enabled: bool,
    pub tests_skipping: bool,
    pub code_coverage: bool,
    pub require_git: bool,
    pub known_tests_enabled: bool,
    pub flaky_test_retries_enabled: bool,
    pub early_flake_detection: EarlyFlakeDetection,
    pub test_management: TestManagementSettings,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EarlyFlakeDetection {
    pub enabled: bool,
    /// Duration upper bounds and the total number of executions, sorted by bound.
    pub slow_test_retries: Vec<(Duration, u32)>,
    pub faulty_session_threshold: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TestManagementSettings {
    pub enabled: bool,
    pub attempt_to_fix_retries: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TestManagementResponse {
    pub properties: HashMap<TestKey, TestProperties>,
    /// Number of valid test entries in the response, including entries whose
    /// policy flags are all `false`.
    pub total_tests: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TestKey {
    pub module: String,
    pub suite: String,
    pub name: String,
}

impl TestKey {
    pub fn new(module: &str, suite: &str, name: &str) -> TestKey {
        TestKey {
            module: module.to_string(),
            suite: suite.to_string(),
            name: name.to_string(),
        }
    }
}

fn request_id() -> String {
    format!("{:x}", new_id())
}

/// Telemetry metric names of one endpoint: requests, their duration and their errors.
type Metrics = (&'static str, &'static str, &'static str);

struct ReadResponse {
    value: Value,
    bytes: usize,
    /// `true` when served by a live HTTP call, `false` when served from [`ReadCache`].
    live: bool,
}

fn read(
    transport: &Transport,
    cache: Option<&ReadCache>,
    telemetry: Option<&Telemetry>,
    path: &str,
    body: &Value,
    (requests, request_ms, errors): Metrics,
) -> Result<ReadResponse, String> {
    let mut live_call = false;
    let mut live = || {
        telemetry::request(telemetry, requests, request_ms, errors, || {
            let result = transport.post_json(path, body)?;
            live_call = true;
            Ok(result)
        })
        .map_err(|e| e.message)
    };
    let (value, bytes) = match cache {
        Some(cache) => cache.get_or_fetch(path, body, live)?,
        None => live()?,
    };
    Ok(ReadResponse {
        value,
        bytes,
        live: live_call,
    })
}

pub fn fetch_settings(
    transport: &Transport,
    cache: Option<&ReadCache>,
    ctx: &RequestContext,
    telemetry: Option<&Telemetry>,
) -> Result<Settings, String> {
    let body = json!({
        "data": {
            "id": request_id(),
            "type": "ci_app_test_service_libraries_settings",
            "attributes": {
                "service": ctx.service,
                "env": ctx.env,
                "repository_url": ctx.repository_url,
                "branch": ctx.branch,
                "sha": ctx.sha,
                "test_level": "test",
                "configurations": ctx.configurations(),
            }
        }
    });
    let response = read(
        transport,
        cache,
        telemetry,
        "/api/v2/libraries/tests/services/setting",
        &body,
        (
            "git_requests.settings",
            "git_requests.settings_ms",
            "git_requests.settings_errors",
        ),
    )?;
    let settings = parse_settings(&response.value)?;
    if response.live {
        if let Some(t) = telemetry {
            let mut tags = Vec::new();
            if settings.code_coverage {
                tags.push("coverage_enabled:true");
            }
            if settings.early_flake_detection.enabled {
                tags.push("early_flake_detection_enabled:true");
            }
            if settings.flaky_test_retries_enabled {
                tags.push("flaky_test_retries_enabled:true");
            }
            if settings.itr_enabled {
                tags.push("itr_enabled:true");
            }
            if settings.tests_skipping {
                tags.push("itrskip_enabled:true");
            }
            if settings.known_tests_enabled {
                tags.push("known_tests_enabled:true");
            }
            if settings.require_git {
                tags.push("require_git:true");
            }
            if settings.test_management.enabled {
                tags.push("test_management_enabled:true");
            }
            t.count("git_requests.settings_response", &tags);
        }
    }
    Ok(settings)
}

pub fn parse_settings(response: &Value) -> Result<Settings, String> {
    let attrs = response
        .pointer("/data/attributes")
        .ok_or("settings response has no data.attributes")?;
    let flag = |pointer: &str| attrs.pointer(pointer).and_then(Value::as_bool).unwrap_or(false);
    let mut slow_test_retries: Vec<(Duration, u32)> = attrs
        .pointer("/early_flake_detection/slow_test_retries")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(bound, count)| Some((parse_duration(bound)?, u32::try_from(count.as_u64()?).ok()?)))
                .collect()
        })
        .unwrap_or_default();
    slow_test_retries.sort();
    Ok(Settings {
        itr_enabled: flag("/itr_enabled"),
        tests_skipping: flag("/tests_skipping"),
        code_coverage: flag("/code_coverage"),
        require_git: flag("/require_git"),
        known_tests_enabled: flag("/known_tests_enabled"),
        flaky_test_retries_enabled: flag("/flaky_test_retries_enabled"),
        early_flake_detection: EarlyFlakeDetection {
            enabled: flag("/early_flake_detection/enabled"),
            slow_test_retries,
            faulty_session_threshold: attrs
                .pointer("/early_flake_detection/faulty_session_threshold")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
                .unwrap_or(30.0),
        },
        test_management: TestManagementSettings {
            enabled: flag("/test_management/enabled"),
            attempt_to_fix_retries: attrs
                .pointer("/test_management/attempt_to_fix_retries")
                .and_then(Value::as_u64)
                .filter(|n| *n >= 1)
                .and_then(|n| u32::try_from(n).ok()),
        },
    })
}

fn parse_duration(text: &str) -> Option<Duration> {
    let split = text.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let (number, unit) = text.split_at(split);
    let value: f64 = number.parse().ok()?;
    let seconds = match unit {
        "ms" => value / 1000.0,
        "s" => value,
        "m" => value * 60.0,
        "h" => value * 3600.0,
        _ => return None,
    };
    Duration::try_from_secs_f64(seconds).ok()
}

pub fn fetch_known_tests(
    transport: &Transport,
    cache: Option<&ReadCache>,
    ctx: &RequestContext,
    telemetry: Option<&Telemetry>,
) -> Result<HashSet<TestKey>, String> {
    let Some(cache) = cache else {
        return fetch_known_tests_live(transport, None, ctx, telemetry, &mut || {}).map(|(known, _)| known);
    };
    // Cache the merged pagination result under one entry so concurrent test
    // binaries coordinate on a single lock and only the owner emits the
    // pagination summary with the full request duration across all pages.
    let cache_key = known_tests_request(ctx, None);
    let mut live_known = None;
    let (cached, _) = cache.get_or_fetch_with_progress("/api/v2/ci/libraries/tests", &cache_key, |heartbeat| {
        let (known, total_bytes) = fetch_known_tests_live(transport, Some(cache), ctx, telemetry, heartbeat)?;
        let encoded = encode_known_tests(&known);
        live_known = Some(known);
        Ok::<_, String>((encoded, total_bytes))
    })?;
    if let Some(known) = live_known {
        return Ok(known);
    }
    let mut known = HashSet::new();
    collect_known_tests(cached.get("tests"), &mut known);
    Ok(known)
}

fn known_tests_request(ctx: &RequestContext, page_info: Option<Value>) -> Value {
    let mut attributes = json!({
        "service": ctx.service,
        "env": ctx.env,
        "repository_url": ctx.repository_url,
        "sha": ctx.sha,
        "configurations": ctx.configurations(),
    });
    if let Some(page_info) = page_info {
        attributes["page_info"] = page_info;
    }
    json!({
        "data": {
            "id": request_id(),
            "type": "ci_app_libraries_tests_request",
            "attributes": attributes,
        }
    })
}

fn fetch_known_tests_live(
    transport: &Transport,
    cache: Option<&ReadCache>,
    ctx: &RequestContext,
    telemetry: Option<&Telemetry>,
    heartbeat: &mut dyn FnMut(),
) -> Result<(HashSet<TestKey>, usize), String> {
    let fetch_started = Instant::now();
    let mut known = HashSet::new();
    let mut page_state: Option<String> = None;
    let mut pages_fetched = 0usize;
    let mut total_bytes = 0usize;
    let mut total_request_duration = Duration::ZERO;
    for _ in 0..MAX_KNOWN_TESTS_PAGES {
        let page_info = match &page_state {
            Some(state) => json!({ "page_state": state }),
            None => json!({}),
        };
        let body = known_tests_request(ctx, Some(page_info));
        let (value, bytes, live_page) =
            if let Some((cached, bytes)) = cache.and_then(|c| c.get("/api/v2/ci/libraries/tests", &body)) {
                (cached, bytes, false)
            } else {
                let (value, bytes, duration): (Value, usize, Duration) = telemetry::request(
                    telemetry,
                    "known_tests.request",
                    "known_tests.request_ms",
                    "known_tests.request_errors",
                    || transport.post_json_timed("/api/v2/ci/libraries/tests", &body),
                )
                .map_err(|e| e.message)?;
                pages_fetched += 1;
                total_request_duration += duration;
                if let Some(t) = telemetry {
                    t.distribution("known_tests.response_bytes", bytes as f64, &[]);
                }
                (value, bytes, true)
            };
        total_bytes += bytes;
        let attrs = value
            .pointer("/data/attributes")
            .ok_or("known tests response has no data.attributes")?;
        collect_known_tests(attrs.get("tests"), &mut known);
        let has_next = attrs
            .pointer("/page_info/has_next")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cursor = attrs.pointer("/page_info/cursor").and_then(Value::as_str).unwrap_or("");
        let has_more = has_next && !cursor.is_empty();
        // Persist completed pages of multi-page responses so a later binary can
        // resume without re-downloading earlier pages if a subsequent page fails.
        if live_page && (has_more || page_state.is_some()) {
            if let Some(cache) = cache {
                cache.put("/api/v2/ci/libraries/tests", &body, &value, bytes);
            }
        }
        if !has_more {
            if pages_fetched > 0 {
                if let Some(t) = telemetry {
                    t.distribution("known_tests.response_tests", known.len() as f64, &[]);
                    t.distribution("known_tests.pages_fetched", pages_fetched as f64, &[]);
                    t.distribution(
                        "known_tests.total_request_ms",
                        total_request_duration.as_secs_f64() * 1000.0,
                        &[],
                    );
                    t.distribution(
                        "known_tests.total_fetch_ms",
                        fetch_started.elapsed().as_secs_f64() * 1000.0,
                        &[],
                    );
                }
            }
            return Ok((known, total_bytes));
        }
        heartbeat();
        page_state = Some(cursor.to_string());
    }
    Err("known tests pagination did not finish".into())
}

fn collect_known_tests(tests: Option<&Value>, known: &mut HashSet<TestKey>) {
    if let Some(modules) = tests.and_then(Value::as_object) {
        for (module, suites) in modules {
            for (suite, names) in suites.as_object().into_iter().flatten() {
                for name in names.as_array().into_iter().flatten().filter_map(Value::as_str) {
                    known.insert(TestKey::new(module, suite, name));
                }
            }
        }
    }
}

fn encode_known_tests(known: &HashSet<TestKey>) -> Value {
    let mut modules: HashMap<&str, HashMap<&str, Vec<&str>>> = HashMap::new();
    for key in known {
        modules
            .entry(&key.module)
            .or_default()
            .entry(&key.suite)
            .or_default()
            .push(&key.name);
    }
    json!({ "tests": modules })
}

pub fn fetch_test_management(
    transport: &Transport,
    cache: Option<&ReadCache>,
    ctx: &RequestContext,
    telemetry: Option<&Telemetry>,
) -> Result<TestManagementResponse, String> {
    let body = json!({
        "data": {
            "id": request_id(),
            "type": "ci_app_libraries_tests_request",
            "attributes": {
                "repository_url": ctx.repository_url,
                "sha": ctx.sha,
                "commit_message": ctx.commit_message,
            }
        }
    });
    let response = read(
        transport,
        cache,
        telemetry,
        "/api/v2/test/libraries/test-management/tests",
        &body,
        (
            "test_management_tests.request",
            "test_management_tests.request_ms",
            "test_management_tests.request_errors",
        ),
    )?;
    let parsed = parse_test_management(&response.value)?;
    if response.live {
        if let Some(t) = telemetry {
            t.distribution("test_management_tests.response_bytes", response.bytes as f64, &[]);
            t.distribution("test_management_tests.response_tests", parsed.total_tests as f64, &[]);
        }
    }
    Ok(parsed)
}

pub fn parse_test_management(response: &Value) -> Result<TestManagementResponse, String> {
    let modules = response
        .pointer("/data/attributes/modules")
        .and_then(Value::as_object)
        .ok_or("test management response has no data.attributes.modules")?;
    let mut properties = HashMap::new();
    let mut total_tests = 0;
    for (module, module_value) in modules {
        let suites = module_value.get("suites").and_then(Value::as_object);
        for (suite, suite_value) in suites.into_iter().flatten() {
            let tests = suite_value.get("tests").and_then(Value::as_object);
            for (name, test_value) in tests.into_iter().flatten() {
                let Some(props_obj) = test_value.get("properties").and_then(Value::as_object) else {
                    continue;
                };
                let flag = |key: &str| match props_obj.get(key) {
                    None | Some(Value::Null) => Some(false),
                    Some(value) => value.as_bool(),
                };
                let (Some(quarantined), Some(disabled), Some(attempt_to_fix)) =
                    (flag("quarantined"), flag("disabled"), flag("attempt_to_fix"))
                else {
                    continue;
                };
                total_tests += 1;
                if quarantined || disabled || attempt_to_fix {
                    properties.insert(
                        TestKey::new(module, suite, name),
                        TestProperties {
                            quarantined,
                            disabled,
                            attempt_to_fix,
                        },
                    );
                }
            }
        }
    }
    Ok(TestManagementResponse {
        properties,
        total_tests,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_settings_response() {
        let response = json!({"data":{"attributes":{"flaky_test_retries_enabled":true,"known_tests_enabled":true,
            "early_flake_detection":{"enabled":true,"slow_test_retries":{"10s":5,"5s":10,"5m":2,"30s":3},
            "faulty_session_threshold":30},"test_management":{"enabled":true,"attempt_to_fix_retries":2}}}});
        let settings = parse_settings(&response).unwrap();
        assert!(settings.flaky_test_retries_enabled && settings.known_tests_enabled);
        assert_eq!(
            settings.early_flake_detection.slow_test_retries,
            vec![
                (Duration::from_secs(5), 10),
                (Duration::from_secs(10), 5),
                (Duration::from_secs(30), 3),
                (Duration::from_secs(300), 2)
            ]
        );
        assert_eq!(settings.test_management.attempt_to_fix_retries, Some(2));
    }

    #[test]
    fn parses_test_management_response() {
        let response = json!({"data":{"attributes":{"modules":{"m":{"suites":{"s":{"tests":{
            "t":{"properties":{"quarantined":true,"attempt_to_fix":true}}}}}}}}}});
        let parsed = parse_test_management(&response).unwrap();
        assert_eq!(parsed.total_tests, 1);
        assert_eq!(
            parsed.properties[&TestKey::new("m", "s", "t")],
            TestProperties {
                quarantined: true,
                disabled: false,
                attempt_to_fix: true
            }
        );
    }

    #[test]
    fn parse_duration_rejects_overflowing_and_invalid_inputs() {
        assert_eq!(parse_duration("999999999999999999999s"), None);
        assert_eq!(parse_duration("999999999999999999999h"), None);
        assert_eq!(parse_duration("NaNs"), None);
        assert_eq!(parse_duration("infs"), None);
        assert_eq!(parse_duration("-1s"), None);
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
    }

    #[test]
    fn parse_settings_hardens_overflowing_counts_and_invalid_thresholds() {
        let response = json!({
            "data": {
                "attributes": {
                    "early_flake_detection": {
                        "enabled": true,
                        "slow_test_retries": {
                            "5s": 4294967296_u64,
                            "10s": 5,
                            "999999999999999999999s": 3
                        },
                        "faulty_session_threshold": -5.0
                    },
                    "test_management": {
                        "enabled": true,
                        "attempt_to_fix_retries": 4294967296_u64
                    }
                }
            }
        });
        let settings = parse_settings(&response).unwrap();
        assert_eq!(
            settings.early_flake_detection.slow_test_retries,
            vec![(Duration::from_secs(10), 5)]
        );
        assert_eq!(settings.early_flake_detection.faulty_session_threshold, 30.0);
        assert_eq!(settings.test_management.attempt_to_fix_retries, None);

        let over = json!({"data":{"attributes":{"early_flake_detection":{"faulty_session_threshold":101.0}}}});
        assert_eq!(
            parse_settings(&over)
                .unwrap()
                .early_flake_detection
                .faulty_session_threshold,
            30.0
        );

        let zero = json!({"data":{"attributes":{"early_flake_detection":{"faulty_session_threshold":0.0}}}});
        assert_eq!(
            parse_settings(&zero)
                .unwrap()
                .early_flake_detection
                .faulty_session_threshold,
            0.0
        );

        let hundred = json!({"data":{"attributes":{"early_flake_detection":{"faulty_session_threshold":100.0}}}});
        assert_eq!(
            parse_settings(&hundred)
                .unwrap()
                .early_flake_detection
                .faulty_session_threshold,
            100.0
        );
    }

    #[test]
    fn parse_test_management_counts_all_false_entries_and_skips_malformed() {
        let response = json!({
            "data": {
                "attributes": {
                    "modules": {
                        "m": {
                            "suites": {
                                "s": {
                                    "tests": {
                                        "all_false": {"properties": {"quarantined": false, "disabled": false, "attempt_to_fix": false}},
                                        "malformed": {"properties": {"quarantined": "yes"}},
                                        "missing": {}
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        let parsed = parse_test_management(&response).unwrap();
        assert!(parsed.properties.is_empty());
        assert_eq!(parsed.total_tests, 1);
    }

    #[test]
    fn parse_test_management_empty_or_malformed_only_has_zero_total_tests() {
        let empty = json!({"data": {"attributes": {"modules": {}}}});
        let parsed = parse_test_management(&empty).unwrap();
        assert!(parsed.properties.is_empty());
        assert_eq!(parsed.total_tests, 0);

        let malformed_only = json!({
            "data": {
                "attributes": {
                    "modules": {
                        "m": {
                            "suites": {
                                "s": {
                                    "tests": {
                                        "malformed": {"properties": {"quarantined": "yes"}},
                                        "missing": {}
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        let parsed = parse_test_management(&malformed_only).unwrap();
        assert!(parsed.properties.is_empty());
        assert_eq!(parsed.total_tests, 0);
    }

    struct MockServer {
        url: String,
    }

    impl MockServer {
        fn start<F>(handler: F) -> MockServer
        where
            F: Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static,
        {
            use std::io::{BufRead, BufReader, Read, Write};
            use std::net::TcpListener;
            use std::sync::Arc;

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let handler = Arc::new(handler);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let handler = Arc::clone(&handler);
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(stream);
                        let mut request_line = String::new();
                        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                            return;
                        }
                        let path = request_line.split_whitespace().nth(1).unwrap_or("").to_string();
                        let mut content_length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                                break;
                            }
                            if let Some((name, value)) = line.split_once(':') {
                                if name.eq_ignore_ascii_case("content-length") {
                                    content_length = value.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        let _ = reader.read_exact(&mut body);
                        let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let (status, response_body) = handler(&path, &json);
                        let response_bytes = serde_json::to_vec(&response_body).unwrap();
                        let reason = match status {
                            200 => "OK",
                            202 => "Accepted",
                            400 => "Bad Request",
                            _ => "Internal Server Error",
                        };
                        let header = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            response_bytes.len()
                        );
                        let stream = reader.get_mut();
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&response_bytes);
                        let _ = stream.flush();
                    });
                }
            });
            MockServer { url }
        }
    }

    fn test_config(url: &str) -> crate::config::Config {
        crate::config::Config::from_lookup(|key| match key {
            "DD_API_KEY" => Some("k".into()),
            "DD_CIVISIBILITY_AGENTLESS_URL" => Some(url.to_string()),
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED" => Some("1".into()),
            "DD_INSTRUMENTATION_TELEMETRY_URL" => Some(url.to_string()),
            _ => None,
        })
    }

    fn test_context() -> RequestContext {
        RequestContext {
            service: "svc".into(),
            env: "test".into(),
            repository_url: "https://example.com/repo.git".into(),
            branch: "main".into(),
            sha: "abc123".into(),
            ..RequestContext::default()
        }
    }

    fn test_cache(dir: &std::path::Path, config: &crate::config::Config) -> ReadCache {
        let scope = crate::read_cache::Scope::select(&crate::ci::Tags::new(), None, Some(1)).unwrap();
        ReadCache::new(dir.to_path_buf(), &scope, config, "0.3.0")
    }

    #[test]
    fn settings_response_emits_known_tests_and_all_enabled_flags() {
        let server = MockServer::start(|path, _| match path {
            "/api/v2/libraries/tests/services/setting" => (
                200,
                json!({
                    "data": {
                        "attributes": {
                            "code_coverage": true,
                            "early_flake_detection": {"enabled": true},
                            "flaky_test_retries_enabled": true,
                            "itr_enabled": true,
                            "tests_skipping": true,
                            "known_tests_enabled": true,
                            "require_git": true,
                            "test_management": {"enabled": true}
                        }
                    }
                }),
            ),
            _ => (202, json!({})),
        });
        let config = test_config(&server.url);
        let transport = Transport::new(&config, None).unwrap();
        let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();

        fetch_settings(&transport, None, &test_context(), Some(&telemetry)).unwrap();

        let counts = telemetry.recorded_counts();
        let settings_tags = counts
            .iter()
            .find(|(name, _)| *name == "git_requests.settings_response")
            .map(|(_, tags)| tags.clone())
            .expect("git_requests.settings_response emitted");
        assert_eq!(
            settings_tags,
            vec![
                "coverage_enabled:true",
                "early_flake_detection_enabled:true",
                "flaky_test_retries_enabled:true",
                "itr_enabled:true",
                "itrskip_enabled:true",
                "known_tests_enabled:true",
                "require_git:true",
                "test_management_enabled:true",
            ]
        );
        telemetry.stop();
    }

    #[test]
    fn known_tests_pagination_emits_metrics_for_single_and_multi_page() {
        let server = MockServer::start(|path, body| {
            if path != "/api/v2/ci/libraries/tests" {
                return (202, json!({}));
            }
            let sha = body
                .pointer("/data/attributes/sha")
                .and_then(Value::as_str)
                .unwrap_or("");
            let state = body
                .pointer("/data/attributes/page_info/page_state")
                .and_then(Value::as_str);
            match (sha, state) {
                ("single", None) => (
                    200,
                    json!({
                        "data": {
                            "attributes": {
                                "tests": {"m": {"s": ["t1", "t2"]}},
                                "page_info": {"has_next": false}
                            }
                        }
                    }),
                ),
                ("multi", None) => (
                    200,
                    json!({
                        "data": {
                            "attributes": {
                                "tests": {"m": {"s": ["t1"]}},
                                "page_info": {"has_next": true, "cursor": "c2"}
                            }
                        }
                    }),
                ),
                ("multi", Some("c2")) => (
                    200,
                    json!({
                        "data": {
                            "attributes": {
                                "tests": {"m": {"s": ["t2", "t3"]}},
                                "page_info": {"has_next": false}
                            }
                        }
                    }),
                ),
                ("fail_p2", None) => (
                    200,
                    json!({
                        "data": {
                            "attributes": {
                                "tests": {"m": {"s": ["t1"]}},
                                "page_info": {"has_next": true, "cursor": "c2"}
                            }
                        }
                    }),
                ),
                ("fail_p2", Some("c2")) => (400, json!({"error": "bad cursor"})),
                _ => (400, json!({})),
            }
        });

        let config = test_config(&server.url);
        let transport = Transport::new(&config, None).unwrap();
        let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();

        // Single-page retrieval.
        let mut ctx = test_context();
        ctx.sha = "single".into();
        let known = fetch_known_tests(&transport, None, &ctx, Some(&telemetry)).unwrap();
        assert_eq!(known.len(), 2);

        let dists = telemetry.recorded_distributions();
        let val = |metric: &str| {
            dists
                .iter()
                .filter(|(name, _, _)| *name == metric)
                .map(|(_, v, _)| *v)
                .collect::<Vec<_>>()
        };
        assert_eq!(val("known_tests.pages_fetched"), vec![1.0]);
        assert_eq!(val("known_tests.response_tests"), vec![2.0]);
        assert_eq!(val("known_tests.response_bytes").len(), 1);
        let req_ms = val("known_tests.total_request_ms");
        let fetch_ms = val("known_tests.total_fetch_ms");
        assert_eq!(req_ms.len(), 1);
        assert_eq!(fetch_ms.len(), 1);
        assert!(req_ms[0] >= 0.0 && fetch_ms[0] >= req_ms[0]);

        // Multi-page retrieval.
        telemetry.clear_recorded();
        ctx.sha = "multi".into();
        let known = fetch_known_tests(&transport, None, &ctx, Some(&telemetry)).unwrap();
        assert_eq!(known.len(), 3);

        let dists = telemetry.recorded_distributions();
        let val = |metric: &str| {
            dists
                .iter()
                .filter(|(name, _, _)| *name == metric)
                .map(|(_, v, _)| *v)
                .collect::<Vec<_>>()
        };
        assert_eq!(val("known_tests.pages_fetched"), vec![2.0]);
        assert_eq!(val("known_tests.response_tests"), vec![3.0]);
        assert_eq!(val("known_tests.response_bytes").len(), 2);
        let req_ms = val("known_tests.total_request_ms");
        let fetch_ms = val("known_tests.total_fetch_ms");
        assert_eq!(req_ms.len(), 1);
        assert_eq!(fetch_ms.len(), 1);
        assert!(req_ms[0] >= 0.0 && fetch_ms[0] >= req_ms[0]);

        // Failed page 2 emits no pagination summary metrics.
        telemetry.clear_recorded();
        ctx.sha = "fail_p2".into();
        assert!(fetch_known_tests(&transport, None, &ctx, Some(&telemetry)).is_err());
        let dists = telemetry.recorded_distributions();
        assert!(!dists.iter().any(|(name, _, _)| *name == "known_tests.pages_fetched"));
        assert!(!dists.iter().any(|(name, _, _)| *name == "known_tests.total_request_ms"));
        assert!(!dists.iter().any(|(name, _, _)| *name == "known_tests.total_fetch_ms"));
        assert!(!dists.iter().any(|(name, _, _)| *name == "known_tests.response_tests"));

        telemetry.stop();
    }

    #[test]
    fn read_cache_hits_do_not_reemit_response_or_pagination_telemetry() {
        let server = MockServer::start(|path, _| match path {
            "/api/v2/libraries/tests/services/setting" => (
                200,
                json!({
                    "data": {
                        "attributes": {
                            "known_tests_enabled": true,
                            "early_flake_detection": {"enabled": true},
                            "test_management": {"enabled": true}
                        }
                    }
                }),
            ),
            "/api/v2/ci/libraries/tests" => (
                200,
                json!({
                    "data": {
                        "attributes": {
                            "tests": {"m": {"s": ["t1"]}},
                            "page_info": {"has_next": false}
                        }
                    }
                }),
            ),
            "/api/v2/test/libraries/test-management/tests" => (
                200,
                json!({
                    "data": {
                        "attributes": {
                            "modules": {
                                "m": {"suites": {"s": {"tests": {"t1": {"properties": {"quarantined": true}}}}}}
                            }
                        }
                    }
                }),
            ),
            _ => (202, json!({})),
        });

        let dir = std::env::temp_dir().join(format!("dd-test-api-cache-{:x}", new_id()));
        let config = test_config(&server.url);
        let cache = test_cache(&dir, &config);
        let transport = Transport::new(&config, Some(cache.clone())).unwrap();
        let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
        let ctx = test_context();

        // First call populates the cache and emits telemetry.
        fetch_settings(&transport, Some(&cache), &ctx, Some(&telemetry)).unwrap();
        fetch_known_tests(&transport, Some(&cache), &ctx, Some(&telemetry)).unwrap();
        fetch_test_management(&transport, Some(&cache), &ctx, Some(&telemetry)).unwrap();

        assert!(!telemetry.recorded_counts().is_empty());
        assert!(!telemetry.recorded_distributions().is_empty());

        // Second call hits ReadCache and must emit zero request, response, or pagination metrics.
        telemetry.clear_recorded();
        fetch_settings(&transport, Some(&cache), &ctx, Some(&telemetry)).unwrap();
        fetch_known_tests(&transport, Some(&cache), &ctx, Some(&telemetry)).unwrap();
        fetch_test_management(&transport, Some(&cache), &ctx, Some(&telemetry)).unwrap();

        assert!(
            telemetry.recorded_counts().is_empty(),
            "cache hits emitted count metrics: {:?}",
            telemetry.recorded_counts()
        );
        assert!(
            telemetry.recorded_distributions().is_empty(),
            "cache hits emitted distribution metrics: {:?}",
            telemetry.recorded_distributions()
        );

        telemetry.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_known_tests_pagination_emits_single_full_summary() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let page1_calls = Arc::new(AtomicUsize::new(0));
        let page2_calls = Arc::new(AtomicUsize::new(0));
        let p1 = Arc::clone(&page1_calls);
        let p2 = Arc::clone(&page2_calls);
        let server = MockServer::start(move |path, body| {
            if path != "/api/v2/ci/libraries/tests" {
                return (202, json!({}));
            }
            match body
                .pointer("/data/attributes/page_info/page_state")
                .and_then(Value::as_str)
            {
                None => {
                    p1.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(30));
                    (
                        200,
                        json!({
                            "data": {
                                "attributes": {
                                    "tests": {"m": {"s": ["t1"]}},
                                    "page_info": {"has_next": true, "cursor": "c2"}
                                }
                            }
                        }),
                    )
                }
                Some("c2") => {
                    p2.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(30));
                    (
                        200,
                        json!({
                            "data": {
                                "attributes": {
                                    "tests": {"m": {"s": ["t2", "t3"]}},
                                    "page_info": {"has_next": false}
                                }
                            }
                        }),
                    )
                }
                _ => (400, json!({})),
            }
        });

        let dir = std::env::temp_dir().join(format!("dd-test-api-concurrent-pages-{:x}", new_id()));
        let barrier = Arc::new(Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let url = server.url.clone();
                let dir = dir.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let config = test_config(&url);
                    let cache = test_cache(&dir, &config);
                    let transport = Transport::new(&config, Some(cache.clone())).unwrap();
                    let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
                    let ctx = test_context();
                    barrier.wait();
                    let known = fetch_known_tests(&transport, Some(&cache), &ctx, Some(&telemetry)).unwrap();
                    let counts = telemetry.recorded_counts();
                    let dists = telemetry.recorded_distributions();
                    telemetry.stop();
                    (known, counts, dists)
                })
            })
            .collect();

        let expected: HashSet<TestKey> = [
            TestKey::new("m", "s", "t1"),
            TestKey::new("m", "s", "t2"),
            TestKey::new("m", "s", "t3"),
        ]
        .into_iter()
        .collect();

        let mut all_dists = Vec::new();
        let mut emitters = 0usize;
        for handle in handles {
            let (known, counts, dists) = handle.join().unwrap();
            assert_eq!(known, expected);
            if !counts.is_empty() || !dists.is_empty() {
                emitters += 1;
            }
            all_dists.extend(dists);
        }

        assert_eq!(page1_calls.load(Ordering::SeqCst), 1);
        assert_eq!(page2_calls.load(Ordering::SeqCst), 1);
        assert_eq!(emitters, 1, "only the cache owner should emit telemetry");

        let val = |metric: &str| {
            all_dists
                .iter()
                .filter(|(name, _, _)| *name == metric)
                .map(|(_, v, _)| *v)
                .collect::<Vec<_>>()
        };
        assert_eq!(val("known_tests.pages_fetched"), vec![2.0]);
        assert_eq!(val("known_tests.response_tests"), vec![3.0]);
        assert_eq!(val("known_tests.response_bytes").len(), 2);
        let req_ms = val("known_tests.total_request_ms");
        let fetch_ms = val("known_tests.total_fetch_ms");
        assert_eq!(req_ms.len(), 1);
        assert_eq!(fetch_ms.len(), 1);
        assert!(
            req_ms[0] >= 50.0,
            "total_request_ms ({}) must cover both 30ms page requests",
            req_ms[0]
        );
        assert!(fetch_ms[0] >= req_ms[0]);

        // Subsequent cache hit returns the full merged set and emits zero telemetry.
        let config = test_config(&server.url);
        let cache = test_cache(&dir, &config);
        let transport = Transport::new(&config, Some(cache.clone())).unwrap();
        let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
        let cached_known = fetch_known_tests(&transport, Some(&cache), &test_context(), Some(&telemetry)).unwrap();
        assert_eq!(cached_known, expected);
        assert!(telemetry.recorded_counts().is_empty());
        assert!(telemetry.recorded_distributions().is_empty());
        assert_eq!(page1_calls.load(Ordering::SeqCst), 1);
        assert_eq!(page2_calls.load(Ordering::SeqCst), 1);

        telemetry.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_tests_resumes_from_cached_pages_after_later_page_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let page1_calls = Arc::new(AtomicUsize::new(0));
        let page2_calls = Arc::new(AtomicUsize::new(0));
        let p1 = Arc::clone(&page1_calls);
        let p2 = Arc::clone(&page2_calls);
        let server = MockServer::start(move |path, body| {
            if path != "/api/v2/ci/libraries/tests" {
                return (202, json!({}));
            }
            match body
                .pointer("/data/attributes/page_info/page_state")
                .and_then(Value::as_str)
            {
                None => {
                    p1.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        json!({
                            "data": {
                                "attributes": {
                                    "tests": {"m": {"s": ["t1"]}},
                                    "page_info": {"has_next": true, "cursor": "c2"}
                                }
                            }
                        }),
                    )
                }
                Some("c2") => {
                    let attempt = p2.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        (400, json!({"error": "temporary failure"}))
                    } else {
                        (
                            200,
                            json!({
                                "data": {
                                    "attributes": {
                                        "tests": {"m": {"s": ["t2", "t3"]}},
                                        "page_info": {"has_next": false}
                                    }
                                }
                            }),
                        )
                    }
                }
                _ => (400, json!({})),
            }
        });

        let dir = std::env::temp_dir().join(format!("dd-test-api-resume-pages-{:x}", new_id()));
        let config = test_config(&server.url);
        let cache = test_cache(&dir, &config);
        let transport = Transport::new(&config, Some(cache.clone())).unwrap();
        let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
        let ctx = test_context();

        // Attempt 1: page 1 succeeds and is cached, page 2 fails; no pagination summary emitted.
        assert!(fetch_known_tests(&transport, Some(&cache), &ctx, Some(&telemetry)).is_err());
        assert_eq!(page1_calls.load(Ordering::SeqCst), 1);
        assert_eq!(page2_calls.load(Ordering::SeqCst), 1);
        let dists = telemetry.recorded_distributions();
        assert!(!dists.iter().any(|(name, _, _)| *name == "known_tests.pages_fetched"));
        assert!(!dists.iter().any(|(name, _, _)| *name == "known_tests.total_request_ms"));
        assert!(!dists.iter().any(|(name, _, _)| *name == "known_tests.total_fetch_ms"));
        assert!(!dists.iter().any(|(name, _, _)| *name == "known_tests.response_tests"));

        // Attempt 2: reuses cached page 1, fetches only page 2, caches merged result, emits 1 summary.
        telemetry.clear_recorded();
        let known = fetch_known_tests(&transport, Some(&cache), &ctx, Some(&telemetry)).unwrap();
        let expected: HashSet<TestKey> = [
            TestKey::new("m", "s", "t1"),
            TestKey::new("m", "s", "t2"),
            TestKey::new("m", "s", "t3"),
        ]
        .into_iter()
        .collect();
        assert_eq!(known, expected);
        assert_eq!(
            page1_calls.load(Ordering::SeqCst),
            1,
            "page 1 must be reused from cache without repeating the HTTP request"
        );
        assert_eq!(page2_calls.load(Ordering::SeqCst), 2);

        let counts = telemetry.recorded_counts();
        let req_count = counts.iter().filter(|(name, _)| *name == "known_tests.request").count();
        assert_eq!(req_count, 1, "cached page 1 must not emit known_tests.request");

        let dists = telemetry.recorded_distributions();
        let val = |metric: &str| {
            dists
                .iter()
                .filter(|(name, _, _)| *name == metric)
                .map(|(_, v, _)| *v)
                .collect::<Vec<_>>()
        };
        assert_eq!(val("known_tests.response_bytes").len(), 1);
        assert_eq!(val("known_tests.pages_fetched"), vec![1.0]);
        assert_eq!(val("known_tests.response_tests"), vec![3.0]);
        let req_ms = val("known_tests.total_request_ms");
        let fetch_ms = val("known_tests.total_fetch_ms");
        assert_eq!(req_ms.len(), 1);
        assert_eq!(fetch_ms.len(), 1);
        assert!(req_ms[0] >= 0.0 && fetch_ms[0] >= req_ms[0]);

        // Attempt 3: hits the merged cache entry and emits zero telemetry.
        telemetry.clear_recorded();
        let cached = fetch_known_tests(&transport, Some(&cache), &ctx, Some(&telemetry)).unwrap();
        assert_eq!(cached, expected);
        assert_eq!(page1_calls.load(Ordering::SeqCst), 1);
        assert_eq!(page2_calls.load(Ordering::SeqCst), 2);
        assert!(telemetry.recorded_counts().is_empty());
        assert!(telemetry.recorded_distributions().is_empty());

        telemetry.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_tests_concurrent_waiters_reelect_one_owner_after_page_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let page1_calls = Arc::new(AtomicUsize::new(0));
        let page2_calls = Arc::new(AtomicUsize::new(0));
        let owner_at_page2 = Arc::new(Barrier::new(2));
        let p1 = Arc::clone(&page1_calls);
        let p2 = Arc::clone(&page2_calls);
        let at_p2 = Arc::clone(&owner_at_page2);

        let server = MockServer::start(move |path, body| {
            if path != "/api/v2/ci/libraries/tests" {
                return (202, json!({}));
            }
            match body
                .pointer("/data/attributes/page_info/page_state")
                .and_then(Value::as_str)
            {
                None => {
                    p1.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        json!({
                            "data": {
                                "attributes": {
                                    "tests": {"m": {"s": ["t1"]}},
                                    "page_info": {"has_next": true, "cursor": "c2"}
                                }
                            }
                        }),
                    )
                }
                Some("c2") => {
                    let attempt = p2.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        at_p2.wait();
                        std::thread::sleep(Duration::from_millis(80));
                        (400, json!({"error": "temporary failure"}))
                    } else {
                        std::thread::sleep(Duration::from_millis(100));
                        (
                            200,
                            json!({
                                "data": {
                                    "attributes": {
                                        "tests": {"m": {"s": ["t2", "t3"]}},
                                        "page_info": {"has_next": false}
                                    }
                                }
                            }),
                        )
                    }
                }
                _ => (400, json!({})),
            }
        });

        let dir = std::env::temp_dir().join(format!("dd-test-api-reelect-pages-{:x}", new_id()));
        let url = server.url.clone();

        let owner = {
            let (dir, url) = (dir.clone(), url.clone());
            std::thread::spawn(move || {
                let config = test_config(&url);
                let cache = test_cache(&dir, &config);
                let transport = Transport::new(&config, Some(cache.clone())).unwrap();
                let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
                let res = fetch_known_tests(&transport, Some(&cache), &test_context(), Some(&telemetry));
                let dists = telemetry.recorded_distributions();
                telemetry.stop();
                (res, dists)
            })
        };

        owner_at_page2.wait();

        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let (dir, url) = (dir.clone(), url.clone());
                std::thread::spawn(move || {
                    let config = test_config(&url);
                    let cache = test_cache(&dir, &config);
                    let transport = Transport::new(&config, Some(cache.clone())).unwrap();
                    let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
                    let res = fetch_known_tests(&transport, Some(&cache), &test_context(), Some(&telemetry));
                    let dists = telemetry.recorded_distributions();
                    telemetry.stop();
                    (res, dists)
                })
            })
            .collect();

        let (owner_res, owner_dists) = owner.join().unwrap();
        assert!(owner_res.is_err());
        assert!(!owner_dists
            .iter()
            .any(|(name, _, _)| *name == "known_tests.pages_fetched"));

        let expected: HashSet<TestKey> = [
            TestKey::new("m", "s", "t1"),
            TestKey::new("m", "s", "t2"),
            TestKey::new("m", "s", "t3"),
        ]
        .into_iter()
        .collect();

        let mut summary_pages = Vec::new();
        let mut summary_tests = Vec::new();
        let mut summary_req_ms = 0usize;
        let mut summary_fetch_ms = 0usize;
        for waiter in waiters {
            let (res, dists) = waiter.join().unwrap();
            assert_eq!(res.unwrap(), expected);
            for (name, v, _) in dists {
                match name {
                    "known_tests.pages_fetched" => summary_pages.push(v),
                    "known_tests.response_tests" => summary_tests.push(v),
                    "known_tests.total_request_ms" => summary_req_ms += 1,
                    "known_tests.total_fetch_ms" => summary_fetch_ms += 1,
                    _ => {}
                }
            }
        }

        assert_eq!(page1_calls.load(Ordering::SeqCst), 1, "page 1 must be reused");
        assert_eq!(
            page2_calls.load(Ordering::SeqCst),
            2,
            "only one elected waiter may fetch page 2"
        );
        assert_eq!(summary_pages, vec![1.0], "exactly one pagination summary");
        assert_eq!(summary_tests, vec![3.0], "summary reports full merged test count");
        assert_eq!(summary_req_ms, 1);
        assert_eq!(summary_fetch_ms, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_tests_waiters_do_not_duplicate_summaries_after_elected_retry_fails() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let page1_calls = Arc::new(AtomicUsize::new(0));
        let page2_calls = Arc::new(AtomicUsize::new(0));
        let owner_at_page2 = Arc::new(Barrier::new(2));
        let waiters_ready = Arc::new(Barrier::new(4));
        let p1 = Arc::clone(&page1_calls);
        let p2 = Arc::clone(&page2_calls);
        let at_p2 = Arc::clone(&owner_at_page2);
        let ready = Arc::clone(&waiters_ready);

        let server = MockServer::start(move |path, body| {
            if path != "/api/v2/ci/libraries/tests" {
                return (202, json!({}));
            }
            match body
                .pointer("/data/attributes/page_info/page_state")
                .and_then(Value::as_str)
            {
                None => {
                    p1.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        json!({
                            "data": {
                                "attributes": {
                                    "tests": {"m": {"s": ["t1"]}},
                                    "page_info": {"has_next": true, "cursor": "c2"}
                                }
                            }
                        }),
                    )
                }
                Some("c2") => {
                    let attempt = p2.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        at_p2.wait();
                        ready.wait();
                        std::thread::sleep(Duration::from_millis(80));
                        (400, json!({"error": "initial failure"}))
                    } else if attempt == 1 {
                        std::thread::sleep(Duration::from_millis(120));
                        (400, json!({"error": "elected retry failure"}))
                    } else {
                        (
                            200,
                            json!({
                                "data": {
                                    "attributes": {
                                        "tests": {"m": {"s": ["t2", "t3"]}},
                                        "page_info": {"has_next": false}
                                    }
                                }
                            }),
                        )
                    }
                }
                _ => (400, json!({})),
            }
        });

        let dir = std::env::temp_dir().join(format!("dd-test-api-retry-fails-{:x}", new_id()));
        let url = server.url.clone();

        let owner = {
            let (dir, url) = (dir.clone(), url.clone());
            std::thread::spawn(move || {
                let config = test_config(&url);
                let cache = test_cache(&dir, &config);
                let transport = Transport::new(&config, Some(cache.clone())).unwrap();
                let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
                let res = fetch_known_tests(&transport, Some(&cache), &test_context(), Some(&telemetry));
                let dists = telemetry.recorded_distributions();
                telemetry.stop();
                (res, dists)
            })
        };

        owner_at_page2.wait();

        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let (dir, url, ready) = (dir.clone(), url.clone(), Arc::clone(&waiters_ready));
                std::thread::spawn(move || {
                    let config = test_config(&url);
                    let cache = test_cache(&dir, &config);
                    let transport = Transport::new(&config, Some(cache.clone())).unwrap();
                    let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
                    ready.wait();
                    let res = fetch_known_tests(&transport, Some(&cache), &test_context(), Some(&telemetry));
                    let dists = telemetry.recorded_distributions();
                    telemetry.stop();
                    (res, dists)
                })
            })
            .collect();

        let (owner_res, owner_dists) = owner.join().unwrap();
        assert!(owner_res.is_err());
        assert!(!owner_dists
            .iter()
            .any(|(name, _, _)| *name == "known_tests.pages_fetched"));

        for waiter in waiters {
            let (res, dists) = waiter.join().unwrap();
            assert!(
                res.is_err(),
                "waiters must not fall through to unlocked fetches after elected retry fails"
            );
            assert!(
                !dists.iter().any(|(name, _, _)| *name == "known_tests.pages_fetched"),
                "no pagination summary may be emitted without holding the lock"
            );
        }

        assert_eq!(page1_calls.load(Ordering::SeqCst), 1, "page 1 must be reused");
        assert_eq!(
            page2_calls.load(Ordering::SeqCst),
            2,
            "only initial owner and elected retry may request page 2"
        );

        // Once the backend recovers, a fresh caller acquires the lock, reuses
        // cached page 1, fetches page 2 once, and emits one pagination summary.
        let config = test_config(&url);
        let cache = test_cache(&dir, &config);
        let transport = Transport::new(&config, Some(cache.clone())).unwrap();
        let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
        let recovered = fetch_known_tests(&transport, Some(&cache), &test_context(), Some(&telemetry)).unwrap();
        let dists = telemetry.recorded_distributions();
        telemetry.stop();

        let expected: HashSet<TestKey> = [
            TestKey::new("m", "s", "t1"),
            TestKey::new("m", "s", "t2"),
            TestKey::new("m", "s", "t3"),
        ]
        .into_iter()
        .collect();
        assert_eq!(recovered, expected);
        assert_eq!(page1_calls.load(Ordering::SeqCst), 1);
        assert_eq!(page2_calls.load(Ordering::SeqCst), 3);
        let pages: Vec<f64> = dists
            .iter()
            .filter(|(name, _, _)| *name == "known_tests.pages_fetched")
            .map(|(_, v, _)| *v)
            .collect();
        assert_eq!(pages, vec![1.0]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_tests_preserves_results_when_merged_cache_write_fails() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let page1_calls = Arc::new(AtomicUsize::new(0));
        let page2_calls = Arc::new(AtomicUsize::new(0));
        let owner_at_page2 = Arc::new(Barrier::new(2));
        let waiters_ready = Arc::new(Barrier::new(4));
        let p1 = Arc::clone(&page1_calls);
        let p2 = Arc::clone(&page2_calls);
        let at_p2 = Arc::clone(&owner_at_page2);
        let ready = Arc::clone(&waiters_ready);

        let server = MockServer::start(move |path, body| {
            if path != "/api/v2/ci/libraries/tests" {
                return (202, json!({}));
            }
            match body
                .pointer("/data/attributes/page_info/page_state")
                .and_then(Value::as_str)
            {
                None => {
                    p1.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        json!({
                            "data": {
                                "attributes": {
                                    "tests": {"m": {"s": ["t1"]}},
                                    "page_info": {"has_next": true, "cursor": "c2"}
                                }
                            }
                        }),
                    )
                }
                Some("c2") => {
                    if p2.fetch_add(1, Ordering::SeqCst) == 0 {
                        at_p2.wait();
                        ready.wait();
                        std::thread::sleep(Duration::from_millis(80));
                    }
                    (
                        200,
                        json!({
                            "data": {
                                "attributes": {
                                    "tests": {"m": {"s": ["t2", "t3"]}},
                                    "page_info": {"has_next": false}
                                }
                            }
                        }),
                    )
                }
                _ => (400, json!({})),
            }
        });

        let dir = std::env::temp_dir().join(format!("dd-test-api-write-fail-{:x}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = server.url.clone();
        let setup_config = test_config(&url);
        let setup_cache = test_cache(&dir, &setup_config);
        let blocked_merged = setup_cache.entry_path(
            "/api/v2/ci/libraries/tests",
            &known_tests_request(&test_context(), None),
        );
        std::fs::create_dir(&blocked_merged).unwrap();

        let owner = {
            let (dir, url) = (dir.clone(), url.clone());
            std::thread::spawn(move || {
                let config = test_config(&url);
                let cache = test_cache(&dir, &config);
                let transport = Transport::new(&config, Some(cache.clone())).unwrap();
                fetch_known_tests(&transport, Some(&cache), &test_context(), None)
            })
        };

        owner_at_page2.wait();

        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let (dir, url, ready) = (dir.clone(), url.clone(), Arc::clone(&waiters_ready));
                std::thread::spawn(move || {
                    let config = test_config(&url);
                    let cache = test_cache(&dir, &config);
                    let transport = Transport::new(&config, Some(cache.clone())).unwrap();
                    ready.wait();
                    fetch_known_tests(&transport, Some(&cache), &test_context(), None)
                })
            })
            .collect();

        let expected: HashSet<TestKey> = [
            TestKey::new("m", "s", "t1"),
            TestKey::new("m", "s", "t2"),
            TestKey::new("m", "s", "t3"),
        ]
        .into_iter()
        .collect();

        assert_eq!(owner.join().unwrap().unwrap(), expected);
        for waiter in waiters {
            assert_eq!(
                waiter.join().unwrap().unwrap(),
                expected,
                "waiters must still obtain known tests when the merged cache entry cannot be written"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_tests_stays_coordinated_when_failure_marker_unavailable() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let page1_calls = Arc::new(AtomicUsize::new(0));
        let page2_calls = Arc::new(AtomicUsize::new(0));
        let active_page2 = Arc::new(AtomicUsize::new(0));
        let max_active_page2 = Arc::new(AtomicUsize::new(0));
        let owner_at_page2 = Arc::new(Barrier::new(2));
        let waiters_ready = Arc::new(Barrier::new(4));
        let p1 = Arc::clone(&page1_calls);
        let p2 = Arc::clone(&page2_calls);
        let active = Arc::clone(&active_page2);
        let max_active = Arc::clone(&max_active_page2);
        let at_p2 = Arc::clone(&owner_at_page2);
        let ready = Arc::clone(&waiters_ready);

        let server = MockServer::start(move |path, body| {
            if path != "/api/v2/ci/libraries/tests" {
                return (202, json!({}));
            }
            match body
                .pointer("/data/attributes/page_info/page_state")
                .and_then(Value::as_str)
            {
                None => {
                    p1.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        json!({
                            "data": {
                                "attributes": {
                                    "tests": {"m": {"s": ["t1"]}},
                                    "page_info": {"has_next": true, "cursor": "c2"}
                                }
                            }
                        }),
                    )
                }
                Some("c2") => {
                    let running = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(running, Ordering::SeqCst);
                    let attempt = p2.fetch_add(1, Ordering::SeqCst);
                    let response = if attempt == 0 {
                        at_p2.wait();
                        ready.wait();
                        std::thread::sleep(Duration::from_millis(80));
                        (400, json!({"error": "initial failure"}))
                    } else if attempt == 1 {
                        std::thread::sleep(Duration::from_millis(120));
                        (400, json!({"error": "elected retry failure"}))
                    } else {
                        std::thread::sleep(Duration::from_millis(80));
                        (
                            200,
                            json!({
                                "data": {
                                    "attributes": {
                                        "tests": {"m": {"s": ["t2", "t3"]}},
                                        "page_info": {"has_next": false}
                                    }
                                }
                            }),
                        )
                    };
                    active.fetch_sub(1, Ordering::SeqCst);
                    response
                }
                _ => (400, json!({})),
            }
        });

        let dir = std::env::temp_dir().join(format!("dd-test-api-err-unavailable-{:x}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = server.url.clone();
        let setup_config = test_config(&url);
        let setup_cache = test_cache(&dir, &setup_config);
        let blocked_err = setup_cache.err_path(
            "/api/v2/ci/libraries/tests",
            &known_tests_request(&test_context(), None),
        );
        std::fs::create_dir(&blocked_err).unwrap();

        let owner = {
            let (dir, url) = (dir.clone(), url.clone());
            std::thread::spawn(move || {
                let config = test_config(&url);
                let cache = test_cache(&dir, &config);
                let transport = Transport::new(&config, Some(cache.clone())).unwrap();
                let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
                let res = fetch_known_tests(&transport, Some(&cache), &test_context(), Some(&telemetry));
                let dists = telemetry.recorded_distributions();
                telemetry.stop();
                (res, dists)
            })
        };

        owner_at_page2.wait();

        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let (dir, url, ready) = (dir.clone(), url.clone(), Arc::clone(&waiters_ready));
                std::thread::spawn(move || {
                    let config = test_config(&url);
                    let cache = test_cache(&dir, &config);
                    let transport = Transport::new(&config, Some(cache.clone())).unwrap();
                    let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
                    ready.wait();
                    let res = fetch_known_tests(&transport, Some(&cache), &test_context(), Some(&telemetry));
                    let dists = telemetry.recorded_distributions();
                    telemetry.stop();
                    (res, dists)
                })
            })
            .collect();

        let expected: HashSet<TestKey> = [
            TestKey::new("m", "s", "t1"),
            TestKey::new("m", "s", "t2"),
            TestKey::new("m", "s", "t3"),
        ]
        .into_iter()
        .collect();

        let (owner_res, owner_dists) = owner.join().unwrap();
        assert!(owner_res.is_err());
        assert!(!owner_dists
            .iter()
            .any(|(name, _, _)| *name == "known_tests.pages_fetched"));

        let mut ok_count = 0usize;
        let mut err_count = 0usize;
        let mut pages_fetched_values = Vec::new();
        for waiter in waiters {
            let (res, dists) = waiter.join().unwrap();
            match res {
                Ok(known) => {
                    assert_eq!(known, expected);
                    ok_count += 1;
                }
                Err(_) => err_count += 1,
            }
            for (name, value, _) in dists {
                if name == "known_tests.pages_fetched" {
                    pages_fetched_values.push(value);
                }
            }
        }

        assert_eq!(
            err_count, 1,
            "only the elected retry should see the second page-2 failure"
        );
        assert_eq!(
            ok_count, 2,
            "remaining waiters should recover via the coordinated owner"
        );
        assert_eq!(page1_calls.load(Ordering::SeqCst), 1, "page 1 must be reused");
        assert_eq!(
            page2_calls.load(Ordering::SeqCst),
            3,
            "initial owner, elected retry, and one coordinated recovery owner should fetch page 2"
        );
        assert_eq!(
            max_active_page2.load(Ordering::SeqCst),
            1,
            "page-2 retries must stay serialized under the merged-result lock"
        );
        assert_eq!(
            pages_fetched_values,
            vec![1.0],
            "only the coordinated recovery owner should emit a pagination summary"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
