// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Instrumentation telemetry in the `civisibility` namespace, with the metric
//! names and tags other Test Optimization libraries use.

use crate::config::Config;
use dd_test_core::debug;
use libdd_capabilities_impl::NativeCapabilities;
use libdd_telemetry::config::TelemetryEndpoint;
use libdd_telemetry::data::metrics::{MetricNamespace, MetricType};
use libdd_telemetry::metrics::ContextKey;
use libdd_telemetry::worker::{TelemetryWorkerBuilder, TelemetryWorkerFlavor, TelemetryWorkerHandle};
use libdd_types::tag::Tag;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const REQUEST_TIMEOUT_MS: u64 = 2000;

pub struct Telemetry {
    handle: TelemetryWorkerHandle<NativeCapabilities>,
    contexts: Mutex<HashMap<(&'static str, bool), ContextKey>>,
    counts: Mutex<HashMap<(&'static str, Vec<Tag>), u64>>,
}

impl Telemetry {
    pub fn start(
        config: &Config,
        service: &str,
        env: &str,
        rustc_version: &str,
        library_version: &str,
    ) -> Option<Telemetry> {
        if !config.telemetry_enabled {
            return None;
        }
        let mut builder = TelemetryWorkerBuilder::new_fetch_host(
            service.to_string(),
            "rust".to_string(),
            rustc_version.to_string(),
            library_version.to_string(),
        );
        builder.application.env = Some(env.to_string());
        builder.flavor = TelemetryWorkerFlavor::Full;
        builder.config = match worker_config(config) {
            Ok(worker_config) => worker_config,
            Err(error) => {
                debug!("telemetry is disabled: {error}");
                return None;
            }
        };
        let handle = match builder.run::<NativeCapabilities>() {
            Ok(handle) => handle,
            Err(error) => {
                debug!("telemetry is disabled: {error}");
                return None;
            }
        };
        let _ = handle.send_start();
        Some(Telemetry {
            handle,
            contexts: Mutex::new(HashMap::new()),
            counts: Mutex::new(HashMap::new()),
        })
    }

    fn context_key(&self, name: &'static str, distribution: bool) -> ContextKey {
        let mut contexts = self.contexts.lock().unwrap_or_else(|e| e.into_inner());
        *contexts.entry((name, distribution)).or_insert_with(|| {
            let kind = if distribution {
                MetricType::Distribution
            } else {
                MetricType::Count
            };
            self.handle
                .register_metric_context(name.to_string(), Vec::new(), kind, true, MetricNamespace::Civisibility)
        })
    }

    fn push_point(&self, name: &'static str, distribution: bool, value: f64, tags: Vec<Tag>) {
        let key = self.context_key(name, distribution);
        if !self.handle.try_add_point(value, &key, tags) {
            debug!("telemetry metric point dropped: {name}");
        }
    }

    fn flush_counts(&self) {
        let counts = {
            let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *counts)
        };
        for ((name, tags), count) in counts {
            if count > 0 {
                self.push_point(name, false, count as f64, tags);
            }
        }
    }

    pub fn count(&self, name: &'static str, tags: &[&str]) {
        let tags = parse_tags(tags);
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        *counts.entry((name, tags)).or_insert(0) += 1;
    }

    pub fn distribution(&self, name: &'static str, value: f64, tags: &[&str]) {
        self.push_point(name, true, value, parse_tags(tags));
    }

    /// Sends what is buffered. Waits at most one second, since every test
    /// binary pays this wait when the telemetry endpoint is unreachable.
    pub fn stop(&self) {
        self.flush_counts();
        let _ = self.handle.send_stop();
        self.handle
            .wait_for_shutdown_deadline(Instant::now() + SHUTDOWN_TIMEOUT);
    }
}

fn parse_tags(tags: &[&str]) -> Vec<Tag> {
    tags.iter()
        .filter_map(|tag| tag.split_once(':'))
        .filter_map(|(key, value)| Tag::new(key, value).ok())
        .collect()
}

fn worker_config(config: &Config) -> Result<libdd_telemetry::config::Config, String> {
    let mut worker_config = libdd_telemetry::config::Config::default();
    worker_config.direct_submission_enabled = true;
    let url = config
        .telemetry_url
        .clone()
        .or_else(|| config.intake_url.clone())
        .unwrap_or_else(|| format!("https://instrumentation-telemetry-intake.{}", config.site));
    let endpoint = TelemetryEndpoint {
        url: Some(url),
        api_key: Some(config.api_key.clone()),
        timeout_ms: REQUEST_TIMEOUT_MS,
        ..TelemetryEndpoint::default()
    };
    worker_config.set_endpoint(endpoint).map_err(|e| e.to_string())?;
    Ok(worker_config)
}

/// Metric tags for a request error, by HTTP status or as a network error.
pub fn error_tags(status: Option<u16>) -> Vec<String> {
    match status {
        Some(status) if (400..500).contains(&status) => {
            vec![
                "error_type:status_code_4xx_response".into(),
                format!("status_code:{status}"),
            ]
        }
        Some(status) if status >= 500 => {
            vec![
                "error_type:status_code_5xx_response".into(),
                format!("status_code:{status}"),
            ]
        }
        Some(_) => vec!["error_type:status_code".into()],
        None => vec!["error_type:network".into()],
    }
}

/// Times a backend request and reports `<prefix>.request`, `_ms` and `_errors`.
pub fn request<T>(
    telemetry: Option<&Telemetry>,
    request: &'static str,
    request_ms: &'static str,
    errors: &'static str,
    call: impl FnOnce() -> Result<T, crate::transport::RequestError>,
) -> Result<T, crate::transport::RequestError> {
    let started = Instant::now();
    let result = call();
    if let Some(t) = telemetry {
        t.count(request, &[]);
        t.distribution(request_ms, started.elapsed().as_secs_f64() * 1000.0, &[]);
        if let Err(error) = &result {
            let tags = error_tags(error.status);
            t.count(errors, &tags.iter().map(String::as_str).collect::<Vec<_>>());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;

    fn url(env: &[(&str, &str)]) -> String {
        let env: HashMap<&str, &str> = env.iter().copied().collect();
        let config = Config::from_lookup(|key| env.get(key).map(|v| v.to_string()));
        worker_config(&config).unwrap().endpoint().unwrap().url().to_string()
    }

    fn read_http_body(stream: &mut TcpStream) -> Vec<u8> {
        let mut reader = BufReader::new(stream);
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).unwrap();
            if read == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().unwrap();
                }
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).unwrap();
        body
    }

    fn collect_series(value: &serde_json::Value, out: &mut HashMap<(String, Vec<String>), f64>) {
        if value.get("request_type").and_then(|v| v.as_str()) == Some("message-batch") {
            if let Some(items) = value.get("payload").and_then(|v| v.as_array()) {
                for item in items {
                    collect_series(item, out);
                }
            }
            return;
        }
        if value.get("request_type").and_then(|v| v.as_str()) != Some("generate-metrics") {
            return;
        }
        let Some(series) = value
            .get("payload")
            .and_then(|v| v.get("series"))
            .and_then(|v| v.as_array())
        else {
            return;
        };
        for entry in series {
            let Some(name) = entry.get("metric").and_then(|v| v.as_str()) else {
                continue;
            };
            let mut tags: Vec<String> = entry
                .get("tags")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|t| t.as_str().map(String::from)).collect())
                .unwrap_or_default();
            tags.sort();
            let sum: f64 = entry
                .get("points")
                .and_then(|v| v.as_array())
                .map(|points| {
                    points
                        .iter()
                        .filter_map(|p| p.as_array().and_then(|pair| pair.get(1)).and_then(|v| v.as_f64()))
                        .sum()
                })
                .unwrap_or(0.0);
            *out.entry((name.to_string(), tags)).or_insert(0.0) += sum;
        }
    }

    #[test]
    fn telemetry_goes_to_the_intake() {
        assert_eq!(
            url(&[("DD_API_KEY", "k"), ("DD_SITE", "datadoghq.eu")]),
            "https://instrumentation-telemetry-intake.datadoghq.eu/api/v2/apmtelemetry"
        );
    }

    #[test]
    fn preserves_counts_when_burst_exceeds_worker_ring_while_startup_is_pending() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (startup_seen_tx, startup_seen_rx) = mpsc::channel();
        let (release_startup_tx, release_startup_rx) = mpsc::channel();

        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            let mut first = true;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let body = read_http_body(&mut stream);
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let is_closing = json.get("request_type").and_then(|v| v.as_str()) == Some("app-closing")
                    || json.get("payload").and_then(|v| v.as_array()).is_some_and(|items| {
                        items
                            .iter()
                            .any(|item| item.get("request_type").and_then(|v| v.as_str()) == Some("app-closing"))
                    });
                if first {
                    first = false;
                    startup_seen_tx.send(()).unwrap();
                    release_startup_rx.recv().unwrap();
                }
                let _ = stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.flush();
                bodies.push(json);
                if is_closing {
                    break;
                }
            }
            bodies
        });

        let config = Config::from_lookup(|key| match key {
            "DD_API_KEY" => Some("k".into()),
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED" => Some("1".into()),
            "DD_INSTRUMENTATION_TELEMETRY_URL" => Some(format!("http://{addr}")),
            _ => None,
        });
        let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();

        // Wait until the telemetry worker is blocked on the startup HTTP response,
        // so it cannot drain its 2,048-slot metric ring during the burst.
        startup_seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        const NORMAL_TESTS: usize = 2_400;
        const RETRY_TESTS: usize = 100;
        for _ in 0..NORMAL_TESTS {
            telemetry.count("event_created", &["test_framework:libtest", "event_type:test"]);
            telemetry.count("event_finished", &["test_framework:libtest", "event_type:test"]);
        }
        for _ in 0..RETRY_TESTS {
            telemetry.count("event_created", &["test_framework:libtest", "event_type:test"]);
            telemetry.count(
                "event_finished",
                &["test_framework:libtest", "event_type:test", "is_retry:true"],
            );
        }

        release_startup_tx.send(()).unwrap();
        telemetry.stop();

        let bodies = server.join().unwrap();
        let mut totals = HashMap::new();
        for body in &bodies {
            collect_series(body, &mut totals);
        }

        let created_key = (
            "event_created".to_string(),
            vec!["event_type:test".to_string(), "test_framework:libtest".to_string()],
        );
        let finished_key = (
            "event_finished".to_string(),
            vec!["event_type:test".to_string(), "test_framework:libtest".to_string()],
        );
        let finished_retry_key = (
            "event_finished".to_string(),
            vec![
                "event_type:test".to_string(),
                "is_retry:true".to_string(),
                "test_framework:libtest".to_string(),
            ],
        );

        assert_eq!(
            totals.get(&created_key).copied(),
            Some((NORMAL_TESTS + RETRY_TESTS) as f64)
        );
        assert_eq!(totals.get(&finished_key).copied(), Some(NORMAL_TESTS as f64));
        assert_eq!(totals.get(&finished_retry_key).copied(), Some(RETRY_TESTS as f64));
    }
}
