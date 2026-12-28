// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use dd_test_core::env::parse_bool;
use std::collections::BTreeMap;
use std::env;

/// The `os.*` and `runtime.*` tag keys reported by this library that
/// `DD_TEST_OPTIMIZATION_RUNTIME_TAGS` may override.
pub const RUNTIME_TAG_KEYS: [&str; 5] = [
    "os.platform",
    "os.architecture",
    "os.version",
    "runtime.name",
    "runtime.version",
];

#[derive(Debug, Clone)]
pub struct Config {
    /// Empty when `DD_API_KEY` is not set.
    pub api_key: String,
    pub site: String,
    /// Replaces every Datadog host, for testing against a fake intake.
    pub intake_url: Option<String>,
    pub service: Option<String>,
    pub env: Option<String>,
    pub session_name: Option<String>,
    /// `DD_TAGS`, added to every event.
    pub tags: BTreeMap<String, String>,
    /// `DD_TEST_OPTIMIZATION_RUNTIME_TAGS`, overriding detected `os.*` and `runtime.*` tags.
    pub runtime_tags: BTreeMap<String, String>,
    /// Warning emitted when `DD_TEST_OPTIMIZATION_RUNTIME_TAGS` is malformed.
    pub runtime_tags_warning: Option<String>,
    pub flaky_retry_enabled: bool,
    pub flaky_retry_count: u32,
    pub total_flaky_retry_count: u32,
    pub early_flake_detection_enabled: bool,
    pub test_management_enabled: bool,
    pub attempt_to_fix_retries: Option<u32>,
    pub debug: bool,
    pub telemetry_enabled: bool,
    pub telemetry_url: Option<String>,
}

impl Config {
    pub fn from_env() -> Config {
        Config::from_lookup(|key| env::var(key).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Config {
        let non_empty = |key: &str| get(key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let flag = |key: &str, default: bool| non_empty(key).and_then(|v| parse_bool(&v)).unwrap_or(default);
        let count = |key: &str| non_empty(key).and_then(|v| v.parse::<u32>().ok());

        let (runtime_tags, runtime_tags_warning) = non_empty("DD_TEST_OPTIMIZATION_RUNTIME_TAGS")
            .map(|v| parse_runtime_tags(&v))
            .unwrap_or_default();

        Config {
            api_key: non_empty("DD_API_KEY").unwrap_or_default(),
            site: non_empty("DD_SITE").unwrap_or_else(|| "datadoghq.com".to_string()),
            intake_url: non_empty("DD_CIVISIBILITY_AGENTLESS_URL").map(|u| u.trim_end_matches('/').to_string()),
            service: non_empty("DD_SERVICE"),
            env: non_empty("DD_ENV"),
            session_name: non_empty("DD_TEST_SESSION_NAME"),
            tags: non_empty("DD_TAGS").map(|v| parse_tags(&v)).unwrap_or_default(),
            runtime_tags,
            runtime_tags_warning,
            flaky_retry_enabled: flag("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", true),
            flaky_retry_count: count("DD_CIVISIBILITY_FLAKY_RETRY_COUNT").unwrap_or(5),
            total_flaky_retry_count: count("DD_CIVISIBILITY_TOTAL_FLAKY_RETRY_COUNT").unwrap_or(1000),
            early_flake_detection_enabled: flag("DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED", true),
            test_management_enabled: flag("DD_TEST_MANAGEMENT_ENABLED", true),
            attempt_to_fix_retries: count("DD_TEST_MANAGEMENT_ATTEMPT_TO_FIX_RETRIES").filter(|n| *n > 0),
            debug: flag("DD_TRACE_DEBUG", false),
            telemetry_enabled: flag("DD_INSTRUMENTATION_TELEMETRY_ENABLED", true),
            telemetry_url: non_empty("DD_INSTRUMENTATION_TELEMETRY_URL").map(|u| u.trim_end_matches('/').to_string()),
        }
    }
}

/// `key:value` pairs separated by commas, or by spaces when there is no comma.
fn parse_tags(value: &str) -> BTreeMap<String, String> {
    let separator = if value.contains(',') { ',' } else { ' ' };
    value
        .split(separator)
        .filter_map(|pair| {
            let (key, value) = pair.split_once(':').unwrap_or((pair, ""));
            let key = key.trim();
            (!key.is_empty()).then(|| (key.to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Parses `DD_TEST_OPTIMIZATION_RUNTIME_TAGS` as a JSON object mapping accepted
/// `os.*`/`runtime.*` tag keys to non-empty trimmed string values.
fn parse_runtime_tags(value: &str) -> (BTreeMap<String, String>, Option<String>) {
    let parsed: serde_json::Value = match serde_json::from_str(value) {
        Ok(parsed) => parsed,
        Err(error) => {
            return (
                BTreeMap::new(),
                Some(format!("ignoring invalid DD_TEST_OPTIMIZATION_RUNTIME_TAGS: {error}")),
            );
        }
    };
    let Some(map) = parsed.as_object() else {
        return (
            BTreeMap::new(),
            Some("ignoring DD_TEST_OPTIMIZATION_RUNTIME_TAGS: expected a JSON object".to_string()),
        );
    };
    let mut overrides = BTreeMap::new();
    for (key, val) in map {
        if !RUNTIME_TAG_KEYS.contains(&key.as_str()) {
            continue;
        }
        let Some(text) = val.as_str() else {
            continue;
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            overrides.insert(key.clone(), trimmed.to_string());
        }
    }
    (overrides, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(vars: &[(&str, &str)]) -> Config {
        let map: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn defaults() {
        let c = config(&[]);
        assert!(c.flaky_retry_enabled && c.test_management_enabled);
        assert_eq!((c.flaky_retry_count, c.total_flaky_retry_count), (5, 1000));
        assert_eq!(
            (c.api_key.as_str(), c.site.as_str(), c.intake_url),
            ("", "datadoghq.com", None)
        );
    }

    #[test]
    fn reads_the_intake_and_feature_switches() {
        let c = config(&[
            ("DD_API_KEY", "key"),
            ("DD_CIVISIBILITY_AGENTLESS_URL", "http://127.0.0.1:5259/"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_ENABLED", "false"),
            ("DD_CIVISIBILITY_FLAKY_RETRY_COUNT", "-3"),
            ("DD_TEST_MANAGEMENT_ATTEMPT_TO_FIX_RETRIES", "0"),
        ]);
        assert!(!c.flaky_retry_enabled);
        assert_eq!(c.flaky_retry_count, 5);
        assert_eq!(c.attempt_to_fix_retries, None);
        assert_eq!(c.api_key, "key");
        assert_eq!(c.intake_url.as_deref(), Some("http://127.0.0.1:5259"));
    }

    #[test]
    fn parses_tags_like_other_libraries() {
        let tags = |value: &str| config(&[("DD_TAGS", value)]).tags.into_iter().collect::<Vec<_>>();
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(tags("team:ci owner:me"), [pair("owner", "me"), pair("team", "ci")]);
        assert_eq!(
            tags("team:ci, url:http://x:1 ,flag,:skipped"),
            [pair("flag", ""), pair("team", "ci"), pair("url", "http://x:1")]
        );
        assert!(config(&[]).tags.is_empty());
    }

    #[test]
    fn runtime_tags_unset_empty_or_whitespace_sets_no_override_or_warning() {
        for c in [
            config(&[]),
            config(&[("DD_TEST_OPTIMIZATION_RUNTIME_TAGS", "")]),
            config(&[("DD_TEST_OPTIMIZATION_RUNTIME_TAGS", "   \t\n  ")]),
        ] {
            assert!(c.runtime_tags.is_empty());
            assert!(c.runtime_tags_warning.is_none());
        }
    }

    #[test]
    fn runtime_tags_parses_all_supported_keys_and_trims_values() {
        let c = config(&[(
            "DD_TEST_OPTIMIZATION_RUNTIME_TAGS",
            r#"{
                "os.platform": "  linux-custom ",
                "os.architecture": "\tx86_64-custom\n",
                "os.version": " 6.12.0 ",
                "runtime.name": " rustc-custom ",
                "runtime.version": " 1.99.0 "
            }"#,
        )]);
        assert!(c.runtime_tags_warning.is_none());
        assert_eq!(
            c.runtime_tags.into_iter().collect::<Vec<_>>(),
            vec![
                ("os.architecture".to_string(), "x86_64-custom".to_string()),
                ("os.platform".to_string(), "linux-custom".to_string()),
                ("os.version".to_string(), "6.12.0".to_string()),
                ("runtime.name".to_string(), "rustc-custom".to_string()),
                ("runtime.version".to_string(), "1.99.0".to_string()),
            ]
        );
    }

    #[test]
    fn runtime_tags_ignores_unknown_unreported_empty_and_non_string_values() {
        let c = config(&[(
            "DD_TEST_OPTIMIZATION_RUNTIME_TAGS",
            r#"{
                "os.version": "6.12.0",
                "os.platform": "   ",
                "os.architecture": "",
                "runtime.name": null,
                "runtime.version": 188,
                "runtime.vendor": "ignored-unreported",
                "runtime.architecture": "ignored-unreported",
                "os.name": "ignored-unknown",
                "custom.key": "ignored",
                "bool_key": true,
                "arr_key": ["a"],
                "obj_key": {"k": "v"}
            }"#,
        )]);
        assert!(c.runtime_tags_warning.is_none());
        assert_eq!(
            c.runtime_tags.into_iter().collect::<Vec<_>>(),
            vec![("os.version".to_string(), "6.12.0".to_string())]
        );
    }

    #[test]
    fn runtime_tags_duplicate_keys_use_last_value() {
        let c = config(&[(
            "DD_TEST_OPTIMIZATION_RUNTIME_TAGS",
            r#"{"os.version":"1.0","os.version":"2.0","runtime.name":"a","runtime.name":"","runtime.version":"1.80","runtime.version":123}"#,
        )]);
        assert!(c.runtime_tags_warning.is_none());
        assert_eq!(
            c.runtime_tags.into_iter().collect::<Vec<_>>(),
            vec![("os.version".to_string(), "2.0".to_string())]
        );
    }

    #[test]
    fn runtime_tags_warns_on_invalid_json_or_non_object() {
        for raw in ["{broken", "[]", "\"text\"", "42", "true", "null"] {
            let c = config(&[("DD_TEST_OPTIMIZATION_RUNTIME_TAGS", raw)]);
            assert!(c.runtime_tags.is_empty(), "raw={raw}");
            assert!(
                c.runtime_tags_warning
                    .as_deref()
                    .is_some_and(|w| w.contains("DD_TEST_OPTIMIZATION_RUNTIME_TAGS")),
                "expected warning for raw={raw}, got {:?}",
                c.runtime_tags_warning
            );
        }
    }
}
