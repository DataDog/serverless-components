// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The logs pipeline, like Go serverless-init's logs agent: the app's stdout/stderr (copied by
//! the lifecycle into a bounded capture channel) and tailed files become Datadog log records,
//! filtered by the processing rules, batched by the shared `datadog-logs-agent` aggregator and
//! sent every 5 s and once more at exit.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use datadog_fips::reqwest_adapter::create_reqwest_client_builder;
use datadog_logs_agent::{
    AggregatorHandle, AggregatorService, Destination, IntakeEntry, LogFlusher, LogFlusherConfig,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, error, warn};

use crate::rules::Rules;
use crate::tags;
use crate::tailer;
use crate::workload::Workload;

/// Go's capture channel size: lines beyond it are dropped.
pub const CAPTURE_CAPACITY: usize = 10_000;
/// Go's `batch_wait`.
const BATCH_WAIT: Duration = Duration::from_secs(5);
/// Go's `logsFlushTimeout`: the exit flush gives up after this.
const EXIT_FLUSH_TIMEOUT: Duration = Duration::from_millis(1500);
/// Go's default `logs_config.zstd_compression_level`.
const ZSTD_LEVEL: i32 = 1;
const MULTI_LINE_WARNING: &str =
    "multi_line processing rules are not supported as global processing rules.";

/// One read of the app's stdout (a line) or stderr (a chunk).
pub struct Captured {
    pub content: Vec<u8>,
    pub is_error: bool,
}

/// Where a log came from.
pub enum Origin<'a> {
    Stdout,
    Stderr,
    File(&'a Path),
}

/// Go's `isEnabled`: only `DD_LOGS_ENABLED=true`, in any case, turns on stdout/stderr capture.
pub fn capture_enabled(dd_logs_enabled: Option<&str>) -> bool {
    dd_logs_enabled.is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

/// Go's `ChannelWriter.Write` for stdout: appends `chunk` to `pending` and returns each
/// complete line without its `\n`. A blank line is an empty line; a last line with no `\n`
/// stays in `pending` for good if no more output comes.
pub fn split_lines(pending: &mut Vec<u8>, chunk: &[u8]) -> Vec<Vec<u8>> {
    pending.extend_from_slice(chunk);
    let Some(last) = pending.iter().rposition(|&b| b == b'\n') else {
        return Vec::new();
    };
    let rest = pending.split_off(last + 1);
    let full = std::mem::replace(pending, rest);
    full[..last]
        .split(|&b| b == b'\n')
        .map(<[u8]>::to_vec)
        .collect()
}

/// Go's `sendPayload`: queues without waiting, or drops the log with a debug log.
pub fn send(tx: &mpsc::Sender<Captured>, content: Vec<u8>, is_error: bool) {
    if tx.try_send(Captured { content, is_error }).is_err() {
        debug!("Log dropped due to full buffer");
    }
}

/// Go's `CreateConfig`: `DD_SOURCE` lowercased, else the workload's default.
fn source(get: &impl Fn(&str) -> Option<String>, default: &str) -> String {
    match get("DD_SOURCE").map(|s| s.to_lowercase()) {
        Some(s) if !s.is_empty() => s,
        _ => default.to_string(),
    }
}

/// Go's channel tailer `getServiceName`: the first non-empty of `DD_SERVICE`, `K_SERVICE`,
/// `CONTAINER_APP_NAME`, lowercased, else `agent`.
fn stdout_service(get: &impl Fn(&str) -> Option<String>) -> String {
    ["DD_SERVICE", "K_SERVICE", "CONTAINER_APP_NAME"]
        .into_iter()
        .filter_map(get)
        .find(|v| !v.is_empty())
        .map_or_else(|| "agent".to_string(), |v| v.to_lowercase())
}

/// The intake URL from the Agent's `logs_config.logs_dd_url` (Go's `parseAddressWithScheme`
/// and `buildURL`): `http(s)://host[:port][/prefix]`, or `host:port` over HTTPS (HTTP when
/// `logs_config.logs_no_ssl` is true). The legacy
/// paths `/v1/input` and `/api/v2/logs` count as no prefix. `None` when unset.
fn custom_intake_url(logs_dd_url: Option<&str>, no_ssl: bool) -> Result<Option<String>, String> {
    let Some(raw) = logs_dd_url else {
        return Ok(None);
    };
    let (scheme, rest) = if let Some(rest) = raw.strip_prefix("https://") {
        ("https", rest)
    } else if let Some(rest) = raw.strip_prefix("http://") {
        ("http", rest)
    } else {
        let Some((host, port)) = raw
            .rsplit_once(':')
            .filter(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok())
        else {
            return Err(format!("could not parse {raw}: missing port in address"));
        };
        let scheme = if no_ssl { "http" } else { "https" };
        return Ok(Some(format!("{scheme}://{host}:{port}/api/v2/logs")));
    };
    let (host, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
    let path = if path == "/v1/input" || path == "/api/v2/logs" {
        ""
    } else {
        path
    };
    Ok(Some(format!("{scheme}://{host}{path}/api/v2/logs")))
}

/// Turns raw logs into records and queues them in the aggregator.
pub struct Shaper {
    source: String,
    stdout_service: String,
    /// Files use `DD_SERVICE` as written, and leave the field out when it's empty.
    file_service: Option<String>,
    base_tags: Vec<String>,
    /// Go's encoder caches the first record's `ddtags` for the whole process.
    tags_cache: OnceLock<String>,
    rules: Rules,
    aggregator: AggregatorHandle,
}

impl Shaper {
    pub fn handle(&self, content: &[u8], origin: Origin<'_>) {
        let Some(message) = self
            .rules
            .apply(String::from_utf8_lossy(content).into_owned())
        else {
            return;
        };
        let (status, service) = match origin {
            Origin::Stdout => ("info", Some(self.stdout_service.clone())),
            Origin::Stderr => ("error", Some(self.stdout_service.clone())),
            Origin::File(_) => ("info", self.file_service.clone()),
        };
        let ddtags = self
            .tags_cache
            .get_or_init(|| {
                let mut tags = self.base_tags.clone();
                if let Origin::File(path) = origin {
                    tags.extend(file_tags(path));
                }
                tags.join(",")
            })
            .clone();
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or_default())
            .unwrap_or_default();
        let entry = IntakeEntry {
            hostname: Some(String::new()),
            service,
            ddsource: Some(self.source.clone()),
            ddtags: Some(ddtags),
            status: Some(status.to_string()),
            ..IntakeEntry::from_message(message, timestamp)
        };
        if let Err(e) = self.aggregator.insert_batch(vec![entry]) {
            debug!("datadog-init: log not queued: {e}");
        }
    }
}

/// A file source's `filename:` and `dirname:` tags.
fn file_tags(path: &Path) -> Vec<String> {
    let mut tags = Vec::new();
    if let Some(name) = path.file_name() {
        tags.push(format!("filename:{}", name.to_string_lossy()));
    }
    if let Some(dir) = path.parent() {
        tags.push(format!("dirname:{}", dir.to_string_lossy()));
    }
    tags
}

pub struct Logs {
    capture: Option<mpsc::Sender<Captured>>,
    consumer: Option<JoinHandle<()>>,
    flusher: LogFlusher,
}

impl Logs {
    /// Starts the pipeline, which Go starts even without an API key, plus capture when
    /// `DD_LOGS_ENABLED` is on and file tailing when `DD_SERVERLESS_LOG_PATH` is set.
    pub fn start(
        workload: &Workload,
        sidecar: bool,
        api_key: &str,
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Logs, Box<dyn std::error::Error>> {
        let raw_rules = get("DD_LOGS_CONFIG_PROCESSING_RULES");
        let rules = Rules::parse(raw_rules.as_deref())
            .map_err(|e| format!("Invalid processing rules: {e}"))?;
        if Rules::has_multi_line(raw_rules.as_deref()) {
            warn!("{MULTI_LINE_WARNING}");
        }

        let mut config = LogFlusherConfig::from_env();
        config.api_key = api_key.to_string();
        config.compression_level = get("DD_LOGS_CONFIG_ZSTD_COMPRESSION_LEVEL")
            .and_then(|v| v.parse().ok())
            .unwrap_or(ZSTD_LEVEL);
        if !matches!(
            config.mode,
            Destination::ObservabilityPipelinesWorker { .. }
        ) && let Some(url) = custom_intake_url(
            get("DD_LOGS_CONFIG_LOGS_DD_URL").as_deref(),
            crate::metrics::parse_bool(get("DD_LOGS_CONFIG_LOGS_NO_SSL").as_deref()),
        )? {
            config.mode = Destination::DatadogUrl { url };
        }
        let client = crate::proxy::apply(create_reqwest_client_builder()?, &get)?;
        let (service, aggregator) = AggregatorService::new();
        tokio::spawn(service.run());
        let flusher = LogFlusher::new(config, client.build()?, aggregator.clone());

        let mut base_tags: Vec<String> = tags::trace_tags(workload, sidecar, &get)
            .into_iter()
            .map(|(k, v)| format!("{k}:{v}"))
            .collect();
        base_tags.sort();
        let shaper = Arc::new(Shaper {
            source: source(&get, workload.default_logs_source()),
            stdout_service: stdout_service(&get),
            file_service: get("DD_SERVICE").filter(|s| !s.is_empty()),
            base_tags,
            tags_cache: OnceLock::new(),
            rules,
            aggregator,
        });

        let (capture, consumer) = if capture_enabled(get("DD_LOGS_ENABLED").as_deref()) {
            let (tx, mut rx) = mpsc::channel::<Captured>(CAPTURE_CAPACITY);
            let shaper = Arc::clone(&shaper);
            let consumer = tokio::spawn(async move {
                while let Some(c) = rx.recv().await {
                    let origin = if c.is_error {
                        Origin::Stderr
                    } else {
                        Origin::Stdout
                    };
                    shaper.handle(&c.content, origin);
                }
            });
            (Some(tx), Some(consumer))
        } else {
            (None, None)
        };

        if let Some(pattern) = tail_path(workload, &get) {
            tailer::start(&pattern, tailer::scan_period(&get), Arc::clone(&shaper));
        }

        let periodic = flusher.clone();
        tokio::spawn(async move {
            let mut retries = Vec::new();
            let mut tick = tokio::time::interval(BATCH_WAIT);
            tick.tick().await;
            loop {
                tick.tick().await;
                retries = periodic.flush(std::mem::take(&mut retries)).await;
            }
        });
        Ok(Logs {
            capture,
            consumer,
            flusher,
        })
    }

    /// The capture channel for the app's stdout/stderr, when capture is on.
    pub fn take_capture(&mut self) -> Option<mpsc::Sender<Captured>> {
        self.capture.take()
    }

    /// Go's exit flush: whatever is queued, within 1.5 s.
    pub async fn shutdown(mut self) {
        self.capture = None;
        let consumer = self.consumer.take();
        let flush = async {
            if let Some(consumer) = consumer {
                let _ = consumer.await;
            }
            self.flusher.flush(Vec::new()).await;
        };
        if tokio::time::timeout(EXIT_FLUSH_TIMEOUT, flush)
            .await
            .is_err()
        {
            error!("datadog-init: logs exit flush timed out");
        }
    }
}

/// Go's `createFileTailingSource`: the path or glob to tail. On App Service with
/// `DD_AAS_INSTANCE_LOGGING_ENABLED` `true` or `1` (any case), the instance's own files under
/// `/home/LogFiles` replace `DD_SERVERLESS_LOG_PATH`; a non-empty
/// `DD_AAS_INSTANCE_LOG_FILE_DESCRIPTOR` narrows them. Variables in that path are expanded.
fn tail_path(workload: &Workload, get: &impl Fn(&str) -> Option<String>) -> Option<String> {
    let instance = get("DD_AAS_INSTANCE_LOGGING_ENABLED")
        .is_some_and(|v| matches!(v.to_lowercase().as_str(), "true" | "1"));
    if *workload == Workload::AppService && instance {
        let path = match get("DD_AAS_INSTANCE_LOG_FILE_DESCRIPTOR").filter(|d| !d.is_empty()) {
            Some(d) => format!("/home/LogFiles/*$COMPUTERNAME*{d}.log"),
            None => "/home/LogFiles/*$COMPUTERNAME*.log".to_string(),
        };
        return Some(expand_env(&path, get));
    }
    get("DD_SERVERLESS_LOG_PATH")
}

/// Go's `os.ExpandEnv` for `$NAME` and `${NAME}` (unset is empty). Any other `$` is kept.
fn expand_env(s: &str, get: &impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, len) = if let Some(braced) = after.strip_prefix('{') {
            match braced.find('}') {
                Some(end) => (&braced[..end], end + 2),
                None => ("", 0),
            }
        } else {
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..end], end)
        };
        if name.is_empty() {
            out.push('$');
            rest = after;
        } else {
            out.push_str(&get(name).unwrap_or_default());
            rest = &after[len..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_path_like_go() {
        let aas = Workload::AppService;
        let aca = Workload::ContainerApp {
            name: "a".to_string(),
        };
        const PATH: (&str, &str) = ("DD_SERVERLESS_LOG_PATH", "/tmp/*.log");
        const HOST: (&str, &str) = ("COMPUTERNAME", "host1");
        // (workload, env, path tailed)
        type Case<'a> = (&'a Workload, &'a [(&'a str, &'a str)], Option<&'a str>);
        let cases: [Case; 7] = [
            (&aas, &[PATH], Some("/tmp/*.log")),
            (&aas, &[], None),
            (
                &aas,
                &[PATH, HOST, ("DD_AAS_INSTANCE_LOGGING_ENABLED", "TRUE")],
                Some("/home/LogFiles/*host1*.log"),
            ),
            (
                &aas,
                &[
                    HOST,
                    ("DD_AAS_INSTANCE_LOGGING_ENABLED", "1"),
                    ("DD_AAS_INSTANCE_LOG_FILE_DESCRIPTOR", "_${HOST_X}app"),
                ],
                Some("/home/LogFiles/*host1*_app.log"),
            ),
            (
                &aas,
                &[
                    HOST,
                    ("DD_AAS_INSTANCE_LOGGING_ENABLED", "1"),
                    ("DD_AAS_INSTANCE_LOG_FILE_DESCRIPTOR", ""),
                ],
                Some("/home/LogFiles/*host1*.log"),
            ),
            (
                &aas,
                &[PATH, ("DD_AAS_INSTANCE_LOGGING_ENABLED", "yes")],
                Some("/tmp/*.log"),
            ),
            (
                &aca,
                &[PATH, ("DD_AAS_INSTANCE_LOGGING_ENABLED", "true")],
                Some("/tmp/*.log"),
            ),
        ];
        for (w, vars, want) in cases {
            let get = |k: &str| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            };
            assert_eq!(tail_path(w, &get).as_deref(), want, "{w:?} {vars:?}");
        }
    }

    #[test]
    fn stdout_lines_split_like_go() {
        // (chunks written, lines sent, left pending)
        let cases: [(&[&str], &[&str], &str); 6] = [
            (&["one\ntwo\n"], &["one", "two"], ""),
            (&["one\n\ntwo\n"], &["one", "", "two"], ""),
            (&["one\nlast"], &["one"], "last"),
            (&["par", "tial\n"], &["partial"], ""),
            (&["no newline"], &[], "no newline"),
            (&["a\r\n"], &["a\r"], ""),
        ];
        for (chunks, want, want_pending) in cases {
            let mut pending = Vec::new();
            let mut got = Vec::new();
            for c in chunks {
                got.extend(split_lines(&mut pending, c.as_bytes()));
            }
            let got: Vec<String> = got
                .into_iter()
                .map(|l| String::from_utf8(l).unwrap())
                .collect();
            assert_eq!(got, *want, "{chunks:?}");
            assert_eq!(pending, want_pending.as_bytes(), "{chunks:?}");
        }
    }

    #[test]
    fn capture_only_on_true() {
        for (v, want) in [
            (Some("true"), true),
            (Some("TRUE"), true),
            (Some("1"), false),
            (None, false),
        ] {
            assert_eq!(capture_enabled(v), want, "{v:?}");
        }
    }

    #[test]
    fn custom_intake_url_like_go() {
        let cases = [
            (None, false, Ok(None)),
            (
                Some("http://fakeintake:80"),
                false,
                Ok(Some("http://fakeintake:80/api/v2/logs")),
            ),
            (
                Some("https://proxy.example/prefix"),
                false,
                Ok(Some("https://proxy.example/prefix/api/v2/logs")),
            ),
            (
                Some("https://proxy.example/api/v2/logs"),
                false,
                Ok(Some("https://proxy.example/api/v2/logs")),
            ),
            (
                Some("http://proxy.example/v1/input"),
                false,
                Ok(Some("http://proxy.example/api/v2/logs")),
            ),
            (
                Some("intake.example:443"),
                false,
                Ok(Some("https://intake.example:443/api/v2/logs")),
            ),
            (
                Some("fakeintake:80"),
                true,
                Ok(Some("http://fakeintake:80/api/v2/logs")),
            ),
            (
                Some("intake.example"),
                false,
                Err("could not parse intake.example: missing port in address".to_string()),
            ),
        ];
        for (raw, no_ssl, want) in cases {
            assert_eq!(
                custom_intake_url(raw, no_ssl),
                want.map(|u| u.map(str::to_string)),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn service_and_source_match_go_cases() {
        for c in crate::cases::load("logs.service") {
            let get = |k: &str| c.input.env.get(k).cloned();
            assert_eq!(
                stdout_service(&get),
                c.expected["service"].as_str().unwrap(),
                "{}",
                c.name
            );
        }
        for c in crate::cases::load("logs.source") {
            let get = |k: &str| c.input.env.get(k).cloned();
            assert_eq!(
                source(&get, &c.input.default),
                c.expected["source"].as_str().unwrap(),
                "{}",
                c.name
            );
        }
    }
}
