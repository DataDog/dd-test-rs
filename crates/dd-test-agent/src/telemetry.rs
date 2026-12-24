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
use libdd_telemetry::worker::{
    LifecycleAction, TelemetryActions, TelemetryWorkerBuilder, TelemetryWorkerFlavor, TelemetryWorkerHandle,
};
use libdd_types::tag::Tag;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const REQUEST_TIMEOUT_MS: u64 = 2000;
const COUNT_FLUSH_INTERVAL: Duration = Duration::from_secs(10);
const MIN_FLUSH_INTERVAL: Duration = Duration::from_millis(10);
const FLUSH_RETRY_DELAY: Duration = Duration::from_millis(5);
const MAX_PENDING_DISTRIBUTIONS: usize = 4_096;

struct PendingDistribution {
    name: &'static str,
    value: f64,
    tags: Vec<Tag>,
}

struct MetricBuffer {
    counts: HashMap<(&'static str, Vec<Tag>), u64>,
    distributions: VecDeque<PendingDistribution>,
    stopped: bool,
}

#[cfg(test)]
#[derive(Default)]
struct RecordedMetrics {
    counts: Vec<(&'static str, Vec<String>)>,
    distributions: Vec<(&'static str, f64, Vec<String>)>,
}

struct TelemetryInner {
    handle: TelemetryWorkerHandle<NativeCapabilities>,
    contexts: Mutex<HashMap<(&'static str, bool), ContextKey>>,
    buffer: Mutex<MetricBuffer>,
    wake: Condvar,
    #[cfg(test)]
    recorded: Mutex<RecordedMetrics>,
}

impl TelemetryInner {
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

    fn push_distribution(&self, name: &'static str, value: f64, tags: Vec<Tag>) {
        let key = self.context_key(name, true);
        if self.handle.try_add_point(value, &key, tags.clone()) {
            return;
        }
        let mut buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        if buffer.distributions.len() >= MAX_PENDING_DISTRIBUTIONS {
            debug!("telemetry distribution point dropped (buffer full): {name}");
            return;
        }
        buffer
            .distributions
            .push_back(PendingDistribution { name, value, tags });
    }

    /// Attempts to enqueue all buffered counts and pending distribution samples.
    /// Returns `true` when every buffered point was accepted by the worker ring,
    /// or `false` if the ring was full and the rejected points were retained.
    fn flush_once(&self) -> bool {
        let (counts, distributions) = {
            let mut buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
            (
                std::mem::take(&mut buffer.counts),
                std::mem::take(&mut buffer.distributions),
            )
        };
        if counts.is_empty() && distributions.is_empty() {
            return true;
        }

        let mut rejected_counts = Vec::new();
        let mut rejected_distributions = VecDeque::new();
        let mut ring_full = false;

        let mut count_iter = counts.into_iter();
        while let Some(((name, tags), count)) = count_iter.next() {
            if count == 0 {
                continue;
            }
            let key = self.context_key(name, false);
            if !self.handle.try_add_point(count as f64, &key, tags.clone()) {
                ring_full = true;
                rejected_counts.push(((name, tags), count));
                rejected_counts.extend(count_iter.filter(|(_, c)| *c > 0));
                break;
            }
        }

        if ring_full {
            rejected_distributions = distributions;
        } else {
            let mut dist_iter = distributions.into_iter();
            while let Some(point) = dist_iter.next() {
                let key = self.context_key(point.name, true);
                if !self.handle.try_add_point(point.value, &key, point.tags.clone()) {
                    ring_full = true;
                    rejected_distributions.push_back(point);
                    rejected_distributions.extend(dist_iter);
                    break;
                }
            }
        }

        if !ring_full {
            return true;
        }

        let mut buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        for ((name, tags), count) in rejected_counts {
            *buffer.counts.entry((name, tags)).or_insert(0) += count;
        }
        let dropped = restore_distributions(&mut buffer.distributions, rejected_distributions);
        if dropped > 0 {
            debug!("telemetry distribution points dropped (buffer full): {dropped}");
        }
        false
    }

    fn flush_until(&self, deadline: Instant) {
        loop {
            if self.flush_once() {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                debug!("telemetry flush timed out before shutdown");
                return;
            }
            let remaining = deadline.saturating_duration_since(now);
            thread::sleep(FLUSH_RETRY_DELAY.min(remaining));
        }
    }
}

pub struct Telemetry {
    inner: Arc<TelemetryInner>,
    flusher: Mutex<Option<JoinHandle<()>>>,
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
        let worker_config = match worker_config(config) {
            Ok(worker_config) => worker_config,
            Err(error) => {
                debug!("telemetry is disabled: {error}");
                return None;
            }
        };
        let flush_interval = worker_config
            .telemetry_heartbeat_interval
            .min(COUNT_FLUSH_INTERVAL)
            .max(MIN_FLUSH_INTERVAL);
        Self::start_with_worker_config(
            worker_config,
            flush_interval,
            service,
            env,
            rustc_version,
            library_version,
        )
    }

    fn start_with_worker_config(
        worker_config: libdd_telemetry::config::Config,
        flush_interval: Duration,
        service: &str,
        env: &str,
        rustc_version: &str,
        library_version: &str,
    ) -> Option<Telemetry> {
        let mut builder = TelemetryWorkerBuilder::new_fetch_host(
            service.to_string(),
            "rust".to_string(),
            rustc_version.to_string(),
            library_version.to_string(),
        );
        builder.application.env = Some(env.to_string());
        builder.flavor = TelemetryWorkerFlavor::Full;
        builder.config = worker_config;
        let handle = match builder.run::<NativeCapabilities>() {
            Ok(handle) => handle,
            Err(error) => {
                debug!("telemetry is disabled: {error}");
                return None;
            }
        };
        let _ = handle.send_start();
        let inner = Arc::new(TelemetryInner {
            handle,
            contexts: Mutex::new(HashMap::new()),
            buffer: Mutex::new(MetricBuffer {
                counts: HashMap::new(),
                distributions: VecDeque::new(),
                stopped: false,
            }),
            wake: Condvar::new(),
            #[cfg(test)]
            recorded: Mutex::new(RecordedMetrics::default()),
        });
        let flusher = spawn_flusher(Arc::clone(&inner), flush_interval);
        Some(Telemetry {
            inner,
            flusher: Mutex::new(flusher),
        })
    }

    pub fn count(&self, name: &'static str, tags: &[&str]) {
        #[cfg(test)]
        {
            let mut sorted: Vec<String> = tags.iter().map(|t| (*t).to_string()).collect();
            sorted.sort();
            self.inner
                .recorded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .counts
                .push((name, sorted));
        }
        let tags = parse_tags(tags);
        let mut buffer = self.inner.buffer.lock().unwrap_or_else(|e| e.into_inner());
        *buffer.counts.entry((name, tags)).or_insert(0) += 1;
    }

    pub fn distribution(&self, name: &'static str, value: f64, tags: &[&str]) {
        #[cfg(test)]
        {
            let mut sorted: Vec<String> = tags.iter().map(|t| (*t).to_string()).collect();
            sorted.sort();
            self.inner
                .recorded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .distributions
                .push((name, value, sorted));
        }
        self.inner.push_distribution(name, value, parse_tags(tags));
    }

    #[cfg(test)]
    pub(crate) fn recorded_counts(&self) -> Vec<(&'static str, Vec<String>)> {
        self.inner
            .recorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .counts
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn recorded_distributions(&self) -> Vec<(&'static str, f64, Vec<String>)> {
        self.inner
            .recorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .distributions
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn clear_recorded(&self) {
        let mut recorded = self.inner.recorded.lock().unwrap_or_else(|e| e.into_inner());
        recorded.counts.clear();
        recorded.distributions.clear();
    }

    fn stop_flusher(&self) {
        {
            let mut buffer = self.inner.buffer.lock().unwrap_or_else(|e| e.into_inner());
            buffer.stopped = true;
        }
        self.inner.wake.notify_all();
        if let Some(flusher) = self.flusher.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = flusher.join();
        }
    }

    /// Enqueues buffered metrics and schedules a non-blocking worker flush
    /// without stopping the telemetry worker.
    pub fn flush(&self) {
        let _ = self.inner.flush_once();
        let _ = self
            .inner
            .handle
            .try_send_msg(TelemetryActions::Lifecycle(LifecycleAction::FlushMetricAggr));
        let _ = self
            .inner
            .handle
            .try_send_msg(TelemetryActions::Lifecycle(LifecycleAction::FlushData));
    }

    /// Sends what is buffered. Waits at most one second, since every test
    /// binary pays this wait when the telemetry endpoint is unreachable.
    pub fn stop(&self) {
        self.stop_with_timeout(SHUTDOWN_TIMEOUT);
    }

    fn stop_with_timeout(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        self.stop_flusher();
        self.inner.flush_until(deadline);
        let _ = self.inner.handle.send_stop();
        self.inner.handle.wait_for_shutdown_deadline(deadline);
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        self.stop_flusher();
    }
}

fn spawn_flusher(inner: Arc<TelemetryInner>, flush_interval: Duration) -> Option<JoinHandle<()>> {
    match thread::Builder::new()
        .name("dd-test-telemetry-flush".into())
        .spawn(move || {
            let mut next_flush = Instant::now() + flush_interval;
            let mut buffer = inner.buffer.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if buffer.stopped {
                    break;
                }
                let now = Instant::now();
                if now >= next_flush {
                    drop(buffer);
                    let _ = inner.flush_once();
                    next_flush = Instant::now() + flush_interval;
                    buffer = inner.buffer.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let remaining = next_flush.saturating_duration_since(now);
                let (guard, _) = inner
                    .wake
                    .wait_timeout(buffer, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                buffer = guard;
            }
        }) {
        Ok(handle) => Some(handle),
        Err(error) => {
            debug!("telemetry periodic flusher disabled: {error}");
            None
        }
    }
}

fn restore_distributions(buffer: &mut VecDeque<PendingDistribution>, rejected: VecDeque<PendingDistribution>) -> usize {
    let mut dropped = 0usize;
    for point in rejected.into_iter().rev() {
        if buffer.len() >= MAX_PENDING_DISTRIBUTIONS {
            let _ = buffer.pop_back();
            dropped += 1;
        }
        buffer.push_front(point);
    }
    dropped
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

/// Metric tags for a request error, by HTTP status, timeout, or network error.
pub fn error_tags(error: &crate::transport::RequestError) -> Vec<String> {
    match error.status {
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
        None if error.timed_out => vec!["error_type:timeout".into()],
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
            let tags = error_tags(error);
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

    fn accept_with_deadline(listener: &TcpListener, deadline: Instant) -> Result<TcpStream, String> {
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("failed to set listener nonblocking: {error}"))?;
        loop {
            if Instant::now() >= deadline {
                return Err("timed out waiting for telemetry connection".into());
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    stream
                        .set_nonblocking(false)
                        .map_err(|error| format!("failed to set stream blocking: {error}"))?;
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .map_err(|error| format!("failed to set stream read timeout: {error}"))?;
                    return Ok(stream);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(format!("failed to accept telemetry connection: {error}")),
            }
        }
    }

    fn is_closing_payload(json: &serde_json::Value) -> bool {
        json.get("request_type").and_then(|v| v.as_str()) == Some("app-closing")
            || json.get("payload").and_then(|v| v.as_array()).is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item.get("request_type").and_then(|v| v.as_str()) == Some("app-closing"))
            })
    }

    #[test]
    fn telemetry_goes_to_the_intake() {
        assert_eq!(
            url(&[("DD_API_KEY", "k"), ("DD_SITE", "datadoghq.eu")]),
            "https://instrumentation-telemetry-intake.datadoghq.eu/api/v2/apmtelemetry"
        );
    }

    #[test]
    fn bounded_mock_intake_times_out_promptly_when_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let started = Instant::now();
        let err = accept_with_deadline(&listener, started + Duration::from_millis(50)).unwrap_err();
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(started.elapsed() < Duration::from_secs(1));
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
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut stream = accept_with_deadline(&listener, deadline)
                    .unwrap_or_else(|err| panic!("timed out waiting for telemetry shutdown: {err}"));
                let body = read_http_body(&mut stream);
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let is_closing = is_closing_payload(&json);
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

    #[test]
    fn flushes_aggregated_counts_before_shutdown_without_double_counting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (first_metrics_tx, first_metrics_rx) = mpsc::channel();

        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            let mut pre_stop_totals = HashMap::new();
            let mut notified = false;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut stream = accept_with_deadline(&listener, deadline)
                    .unwrap_or_else(|err| panic!("timed out waiting for telemetry shutdown: {err}"));
                let body = read_http_body(&mut stream);
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let is_closing = is_closing_payload(&json);
                let _ = stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.flush();
                if !is_closing && !notified {
                    collect_series(&json, &mut pre_stop_totals);
                    let reached_initial_total = |metric: &str| {
                        pre_stop_totals
                            .iter()
                            .any(|((name, _), &count)| name == metric && count >= 25.0)
                    };
                    if reached_initial_total("event_created") && reached_initial_total("event_finished") {
                        notified = true;
                        let _ = first_metrics_tx.send(pre_stop_totals.clone());
                    }
                }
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
        let mut wconfig = worker_config(&config).unwrap();
        wconfig.set_heartbeat_interval(Duration::from_millis(150));
        let telemetry =
            Telemetry::start_with_worker_config(wconfig, Duration::from_millis(50), "svc", "test", "1.91.1", "0.3.0")
                .unwrap();

        for _ in 0..25 {
            telemetry.count("event_created", &["test_framework:libtest", "event_type:test"]);
            telemetry.count("event_finished", &["test_framework:libtest", "event_type:test"]);
        }

        // Wait until periodic uploads deliver the first batch before stop() is called.
        let before_stop = first_metrics_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        for _ in 0..10 {
            telemetry.count("event_created", &["test_framework:libtest", "event_type:test"]);
        }
        for _ in 0..5 {
            telemetry.count("event_finished", &["test_framework:libtest", "event_type:test"]);
        }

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

        assert_eq!(before_stop.get(&created_key).copied(), Some(25.0));
        assert_eq!(before_stop.get(&finished_key).copied(), Some(25.0));
        assert_eq!(totals.get(&created_key).copied(), Some(35.0));
        assert_eq!(totals.get(&finished_key).copied(), Some(30.0));
    }

    fn collect_sketches(value: &serde_json::Value, out: &mut std::collections::HashSet<(String, Vec<String>)>) {
        if value.get("request_type").and_then(|v| v.as_str()) == Some("message-batch") {
            if let Some(items) = value.get("payload").and_then(|v| v.as_array()) {
                for item in items {
                    collect_sketches(item, out);
                }
            }
            return;
        }
        if value.get("request_type").and_then(|v| v.as_str()) != Some("sketches") {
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
            out.insert((name.to_string(), tags));
        }
    }

    #[test]
    fn preserves_counts_and_distributions_when_worker_ring_is_full() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (startup_seen_tx, startup_seen_rx) = mpsc::channel();
        let (release_startup_tx, release_startup_rx) = mpsc::channel();

        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            let mut first = true;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut stream = accept_with_deadline(&listener, deadline)
                    .unwrap_or_else(|err| panic!("timed out waiting for telemetry shutdown: {err}"));
                let body = read_http_body(&mut stream);
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let is_closing = is_closing_payload(&json);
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
        let mut wconfig = worker_config(&config).unwrap();
        wconfig.set_heartbeat_interval(Duration::from_millis(150));
        let telemetry =
            Telemetry::start_with_worker_config(wconfig, Duration::from_millis(25), "svc", "test", "1.91.1", "0.3.0")
                .unwrap();

        // Hold the worker on the startup HTTP response so it cannot drain its 2,048-slot ring.
        startup_seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Fill the 2,048-slot ring, then overflow with tagged distribution samples.
        for _ in 0..2_048 {
            telemetry.distribution("endpoint_payload.bytes", 1.0, &["batch:fill"]);
        }
        for _ in 0..50 {
            telemetry.distribution("endpoint_payload.bytes", 42.0, &["batch:overflow"]);
        }
        for _ in 0..50 {
            telemetry.count("event_created", &["test_framework:libtest", "event_type:test"]);
            telemetry.count("event_finished", &["test_framework:libtest", "event_type:test"]);
        }

        // Let periodic flushes run while the worker ring is still full, exercising
        // rejection retention for both counter totals and overflow distribution samples.
        std::thread::sleep(Duration::from_millis(80));

        release_startup_tx.send(()).unwrap();
        telemetry.stop();

        let bodies = server.join().unwrap();
        let mut totals = HashMap::new();
        let mut sketches = std::collections::HashSet::new();
        for body in &bodies {
            collect_series(body, &mut totals);
            collect_sketches(body, &mut sketches);
        }

        let created_key = (
            "event_created".to_string(),
            vec!["event_type:test".to_string(), "test_framework:libtest".to_string()],
        );
        let finished_key = (
            "event_finished".to_string(),
            vec!["event_type:test".to_string(), "test_framework:libtest".to_string()],
        );

        assert_eq!(totals.get(&created_key).copied(), Some(50.0));
        assert_eq!(totals.get(&finished_key).copied(), Some(50.0));
        assert!(sketches.contains(&("endpoint_payload.bytes".to_string(), vec!["batch:fill".to_string()])));
        assert!(sketches.contains(&("endpoint_payload.bytes".to_string(), vec!["batch:overflow".to_string()])));
    }

    #[test]
    fn stop_honors_shutdown_deadline_when_worker_ring_stays_full() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (startup_seen_tx, startup_seen_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut stream = accept_with_deadline(&listener, deadline).unwrap();
            let _ = read_http_body(&mut stream);
            startup_seen_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });

        let config = Config::from_lookup(|key| match key {
            "DD_API_KEY" => Some("k".into()),
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED" => Some("1".into()),
            "DD_INSTRUMENTATION_TELEMETRY_URL" => Some(format!("http://{addr}")),
            _ => None,
        });
        let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();
        startup_seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        for _ in 0..2_100 {
            telemetry.distribution("endpoint_payload.bytes", 1.0, &[]);
        }
        telemetry.count("event_created", &["test_framework:libtest", "event_type:test"]);

        let started = Instant::now();
        telemetry.stop_with_timeout(Duration::from_millis(150));
        let elapsed = started.elapsed();

        let _ = release_tx.send(());
        server.join().unwrap();

        assert!(
            elapsed < Duration::from_millis(750),
            "stop exceeded shutdown deadline: {elapsed:?}"
        );
    }

    #[test]
    fn restore_distributions_preserves_older_samples_ahead_of_newer_arrivals() {
        let older_count = 100;
        let newer_count = MAX_PENDING_DISTRIBUTIONS;
        let rejected: VecDeque<PendingDistribution> = (0..older_count)
            .map(|i| PendingDistribution {
                name: "endpoint_payload.bytes",
                value: i as f64,
                tags: parse_tags(&["batch:older"]),
            })
            .collect();
        let mut buffer: VecDeque<PendingDistribution> = (0..newer_count)
            .map(|i| PendingDistribution {
                name: "endpoint_payload.bytes",
                value: (older_count + i) as f64,
                tags: parse_tags(&["batch:newer"]),
            })
            .collect();

        let dropped = restore_distributions(&mut buffer, rejected);

        assert_eq!(dropped, older_count);
        assert_eq!(buffer.len(), MAX_PENDING_DISTRIBUTIONS);

        let values: Vec<f64> = buffer.iter().map(|p| p.value).collect();
        let expected: Vec<f64> = (0..MAX_PENDING_DISTRIBUTIONS).map(|i| i as f64).collect();
        assert_eq!(values, expected);
    }

    #[test]
    fn error_tags_distinguishes_timeout_network_and_status_codes() {
        let timeout = crate::transport::RequestError {
            status: None,
            timed_out: true,
            message: "timed out".into(),
        };
        assert_eq!(error_tags(&timeout), vec!["error_type:timeout"]);

        let network = crate::transport::RequestError {
            status: None,
            timed_out: false,
            message: "connection refused".into(),
        };
        assert_eq!(error_tags(&network), vec!["error_type:network"]);

        let bad_request = crate::transport::RequestError {
            status: Some(400),
            timed_out: false,
            message: "bad request".into(),
        };
        assert_eq!(
            error_tags(&bad_request),
            vec!["error_type:status_code_4xx_response", "status_code:400"]
        );

        let server_error = crate::transport::RequestError {
            status: Some(503),
            timed_out: false,
            message: "unavailable".into(),
        };
        assert_eq!(
            error_tags(&server_error),
            vec!["error_type:status_code_5xx_response", "status_code:503"]
        );

        let other_status = crate::transport::RequestError {
            status: Some(302),
            timed_out: false,
            message: "redirect".into(),
        };
        assert_eq!(error_tags(&other_status), vec!["error_type:status_code"]);
    }

    #[test]
    fn request_reports_timeout_and_network_error_types() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut stream = accept_with_deadline(&listener, deadline).unwrap();
                let body = read_http_body(&mut stream);
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let is_closing = is_closing_payload(&json);
                let _ = stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.flush();
                if is_closing {
                    break;
                }
            }
        });

        let config = Config::from_lookup(|key| match key {
            "DD_API_KEY" => Some("k".into()),
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED" => Some("1".into()),
            "DD_INSTRUMENTATION_TELEMETRY_URL" => Some(format!("http://{addr}")),
            _ => None,
        });
        let telemetry = Telemetry::start(&config, "svc", "test", "1.91.1", "0.3.0").unwrap();

        let _: Result<(), _> = request(
            Some(&telemetry),
            "known_tests.request",
            "known_tests.request_ms",
            "known_tests.request_errors",
            || {
                Err(crate::transport::RequestError {
                    status: None,
                    timed_out: true,
                    message: "timed out".into(),
                })
            },
        );
        let _: Result<(), _> = request(
            Some(&telemetry),
            "known_tests.request",
            "known_tests.request_ms",
            "known_tests.request_errors",
            || {
                Err(crate::transport::RequestError {
                    status: None,
                    timed_out: false,
                    message: "refused".into(),
                })
            },
        );

        let counts = telemetry.recorded_counts();
        assert!(counts.contains(&("known_tests.request_errors", vec!["error_type:timeout".into()])));
        assert!(counts.contains(&("known_tests.request_errors", vec!["error_type:network".into()])));

        telemetry.stop();
        server.join().unwrap();
    }

    #[test]
    fn flush_delivers_counts_promptly_while_worker_stays_alive() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (first_metrics_tx, first_metrics_rx) = mpsc::channel();

        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            let mut first_metrics_tx = Some(first_metrics_tx);
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut stream = accept_with_deadline(&listener, deadline)
                    .unwrap_or_else(|err| panic!("timed out waiting for telemetry payload: {err}"));
                let body = read_http_body(&mut stream);
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let is_closing = is_closing_payload(&json);
                let _ = stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.flush();
                let mut batch = HashMap::new();
                collect_series(&json, &mut batch);
                if !batch.is_empty() {
                    if let Some(tx) = first_metrics_tx.take() {
                        let _ = tx.send(batch);
                    }
                }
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
        let mut wconfig = worker_config(&config).unwrap();
        wconfig.set_heartbeat_interval(Duration::from_secs(60));
        let telemetry =
            Telemetry::start_with_worker_config(wconfig, Duration::from_secs(60), "svc", "test", "1.91.1", "0.3.0")
                .unwrap();

        for _ in 0..10 {
            telemetry.count("event_created", &["test_framework:libtest", "event_type:test"]);
        }

        let started = Instant::now();
        telemetry.flush();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "flush should be non-blocking"
        );

        let before_stop = first_metrics_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        for _ in 0..5 {
            telemetry.count("event_created", &["test_framework:libtest", "event_type:test"]);
        }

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
        assert_eq!(before_stop.get(&created_key).copied(), Some(10.0));
        assert_eq!(totals.get(&created_key).copied(), Some(15.0));
    }
}
