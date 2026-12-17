// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! DogStatsD: a UDP listener, the aggregator, and a flusher that sends closed 10 s buckets every
//! 3 s and everything on exit, uncompressed, in the Go Agent's payload format.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use datadog_fips::reqwest_adapter::create_reqwest_client_builder;
use dogstatsd::aggregator::SketchPayload;
use dogstatsd::aggregator::options::Origin;
use dogstatsd::{
    aggregator::{
        AggregatorHandle, AggregatorOptions, AggregatorService, FixedOrigins, FlushResponse,
        HistogramConfig,
    },
    api_key::ApiKeyFactory,
    constants::CONTEXTS,
    datadog::{
        DdDdUrl, MetricsIntakeUrlPrefix, MetricsIntakeUrlPrefixOverride, RetryStrategy, Series,
        SeriesFormat,
    },
    dogstatsd::{DogStatsD, DogStatsDConfig, GoMessageOptions},
    flusher::{Flusher, FlusherConfig},
    metric::{EMPTY_TAGS, SortedTags},
    metric_name::{DEFAULT_NAMESPACE_EXCLUSIONS, MetricNameRules, PrefixRule},
};

use crate::enhanced::{self, Enhanced};
use crate::tags::MetricTags;
use crate::workload::MetricNames;
use tracing::{debug, error, warn};

const DEFAULT_PORT: u16 = 8125;
const DEFAULT_SITE: &str = "datadoghq.com";
/// Go: the demultiplexer's periodic flush.
const FLUSH_INTERVAL: Duration = Duration::from_secs(3);
/// Go's forwarder HTTP timeout.
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// Go's aggregator stop limit (`aggregator_stop_timeout`, main.go): the final flush, open
/// buckets included, up to the payloads handed to the forwarder.
const AGGREGATOR_STOP_TIMEOUT: Duration = Duration::from_secs(2);
/// Go's forwarder stop limit (`forwarder_stop_timeout`, main.go): sending what the final flush
/// queued.
const FORWARDER_STOP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct Metrics {
    /// The DogStatsD aggregator, then the agent's own.
    handles: [AggregatorHandle; 2],
    /// One per intake URL and API key (Go's forwarder sends every payload to each).
    flushers: Vec<Flusher>,
    enhanced: Option<Arc<Enhanced>>,
    heartbeat: Heartbeat,
    otlp: Option<crate::otlp::Pipeline>,
}

impl Metrics {
    /// Starts the aggregators and the periodic flush in the background. With an API key it also
    /// starts DogStatsD (with the agent's DogStatsD tags), OTLP metrics and, when
    /// `DD_ENHANCED_METRICS_ENABLED` allows, the agent's own metrics through a second aggregator
    /// with no tags of its own. Without one Go still runs its aggregator, so only the heartbeat
    /// is sent, with an empty key.
    pub async fn start(
        api_key: Option<&str>,
        names: MetricNames,
        tags: &MetricTags,
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Metrics, Box<dyn std::error::Error>> {
        let dogstatsd_tags = SortedTags::parse(&dogstatsd_tags(
            get("DD_DOGSTATSD_TAGS").as_deref(),
            &tags.dogstatsd,
        ))
        .unwrap_or(EMPTY_TAGS);
        let options = AggregatorOptions {
            count_zeros: true,
            fixed_origins: Some(dogstatsd_origins(&|k: &str| get(k).is_some())),
            histogram: histogram_config(&get),
        };
        let (service, handle) = AggregatorService::with_options(dogstatsd_tags, CONTEXTS, options)?;
        tokio::spawn(service.run());
        let (service, own) = AggregatorService::new(EMPTY_TAGS, CONTEXTS)?;
        tokio::spawn(service.run());

        let client =
            crate::proxy::apply(create_reqwest_client_builder()?.timeout(HTTP_TIMEOUT), &get)?
                .build()?;
        let main = intake_url_prefix(&get)?;
        let mut targets = Vec::new();
        for (url, key) in endpoints(
            api_key.unwrap_or_default(),
            &go_main_url(&get),
            get("DD_ADDITIONAL_ENDPOINTS").as_deref(),
        ) {
            let prefix = match url {
                None => main.clone(),
                Some(url) => match agent_url_prefix(&url) {
                    Ok(prefix) => prefix,
                    Err(e) => {
                        error!("datadog-init: additional endpoint {url} not used: {e}");
                        continue;
                    }
                },
            };
            targets.push((prefix, key));
        }
        let flushers: Vec<Flusher> = targets
            .iter()
            .map(|(prefix, key)| {
                Flusher::new(FlusherConfig {
                    api_key_factory: Arc::new(ApiKeyFactory::new(key)),
                    aggregator_handle: handle.clone(),
                    metrics_intake_url_prefix: prefix.clone(),
                    client: client.clone(),
                    retry_strategy: RetryStrategy::LinearBackoff(3, 1),
                    compression_level: None,
                    series_format: SeriesFormat::Protobuf,
                })
            })
            .collect();
        let heartbeat = Heartbeat {
            client,
            targets: targets
                .iter()
                .map(|(prefix, key)| (format!("{prefix}/api/v1/check_run"), key.clone()))
                .collect(),
        };
        let mut enhanced = None;
        let mut otlp = None;
        if api_key.is_some() {
            let http =
                get("DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_ENDPOINT").filter(|e| !e.is_empty());
            let grpc =
                get("DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_GRPC_ENDPOINT").filter(|e| !e.is_empty());
            if http.is_some() || grpc.is_some() {
                let pipeline = crate::otlp::Pipeline::new(flushers.clone());
                if let Some(endpoint) = http {
                    let port = get("DD_APM_RECEIVER_PORT")
                        .and_then(|p| p.parse().ok())
                        .unwrap_or(8126);
                    crate::otlp::start_http(endpoint, pipeline.clone(), port);
                }
                if let Some(endpoint) = grpc {
                    crate::otlp::start_grpc(endpoint, pipeline.clone());
                }
                otlp = Some(pipeline);
            }
            enhanced = enhanced::enabled(get("DD_ENHANCED_METRICS_ENABLED").as_deref())
                .then(|| Arc::new(Enhanced::start(own.clone(), names, tags)));
            start_dogstatsd(handle.clone(), &get).await;
        }

        let metrics = Metrics {
            handles: [handle, own],
            flushers,
            enhanced,
            heartbeat,
            otlp,
        };
        let periodic = metrics.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(FLUSH_INTERVAL);
            ticks.tick().await;
            loop {
                ticks.tick().await;
                periodic.send(true).await;
            }
        });
        Ok(metrics)
    }

    /// Go's `cloudService.Shutdown` and collector stop: records the agent's shutdown metrics
    /// (`exit_code` is the app's). They are sent by the final `flush`.
    pub fn shutdown_metrics(&self, exit_code: i32) {
        if let Some(e) = &self.enhanced {
            e.shutdown(exit_code);
        }
    }

    /// Go's last two shutdown steps: the aggregator stop (every metric, including the current
    /// bucket and pending OTLP metrics, within 2 s), then the forwarder stop (sending them,
    /// within 3 s). Each overrun logs Go's message and shutdown goes on.
    pub async fn flush(&self) {
        let collect = async {
            if let Some(otlp) = &self.otlp {
                otlp.flush().await;
            }
            self.collect(false).await
        };
        let Ok((series, distributions)) =
            tokio::time::timeout(AGGREGATOR_STOP_TIMEOUT, collect).await
        else {
            error!("completing flushing data on Stop() timed out");
            return;
        };
        if tokio::time::timeout(FORWARDER_STOP_TIMEOUT, self.deliver(series, distributions))
            .await
            .is_err()
        {
            warn!(
                "Timeout emptying new transactions before stopping the forwarder {}s",
                FORWARDER_STOP_TIMEOUT.as_secs()
            );
        }
    }

    /// One Go demultiplexer flush: the buckets (only closed ones with `closed_only`), plus the
    /// heartbeat, to every endpoint.
    async fn send(&self, closed_only: bool) {
        let (series, distributions) = self.collect(closed_only).await;
        self.deliver(series, distributions).await;
    }

    /// The aggregator side of a flush: the buckets (only closed ones with `closed_only`) and the
    /// heartbeat, as Go's serializer's one series and one sketches payload.
    async fn collect(&self, closed_only: bool) -> (Vec<Series>, Vec<SketchPayload>) {
        let mut series = Vec::new();
        let mut distributions = Vec::new();
        // Go has one time sampler: a bucket holding the agent's own series also gets the
        // DogStatsD counter zeros.
        let [dogstatsd, own] = &self.handles;
        let own_buckets = own.series_buckets().await.unwrap_or_default();
        let responses = [
            dogstatsd.flush_with(closed_only, own_buckets).await,
            own.flush_with(closed_only, Vec::new()).await,
        ];
        for response in responses {
            match response {
                Ok(FlushResponse {
                    series: s,
                    distributions: d,
                }) => {
                    series.extend(s);
                    distributions.extend(d);
                }
                Err(e) => error!("datadog-init: metrics not flushed: {e}"),
            }
        }
        // Go's serializer sends one series and one sketches payload per flush.
        let mut all = Heartbeat::running();
        for s in series {
            all.extend(s);
        }
        (vec![all], merge_sketches(distributions))
    }

    /// The forwarder side of a flush: the payloads, plus the heartbeat, to every endpoint.
    async fn deliver(&self, series: Vec<Series>, distributions: Vec<SketchPayload>) {
        let metrics = async {
            for f in &self.flushers {
                f.flush_metrics(series.clone(), distributions.clone()).await;
            }
        };
        tokio::join!(metrics, self.heartbeat.send_up());
    }
}

/// All sketches in one payload, or none.
fn merge_sketches(payloads: Vec<SketchPayload>) -> Vec<SketchPayload> {
    let mut payloads = payloads.into_iter();
    let Some(mut first) = payloads.next() else {
        return Vec::new();
    };
    for p in payloads {
        first.sketches.extend(p.sketches);
    }
    vec![first]
}

/// Starts the DogStatsD listener with Go's settings.
async fn start_dogstatsd(handle: AggregatorHandle, get: &impl Fn(&str) -> Option<String>) {
    let config = DogStatsDConfig {
        host: bind_host(
            // Go's config never sees the sidecar's default for this one (env::at_start).
            parse_bool(crate::env::at_start("DD_DOGSTATSD_NON_LOCAL_TRAFFIC").as_deref()),
            get("DD_BIND_HOST").as_deref(),
        ),
        port: parse_port(get("DD_DOGSTATSD_PORT").as_deref()),
        metric_namespace: None,
        so_rcvbuf: get("DD_DOGSTATSD_SO_RCVBUF").and_then(|v| v.parse().ok()),
        buffer_size: get("DD_DOGSTATSD_BUFFER_SIZE").and_then(|v| v.parse().ok()),
        queue_size: None,
        histograms_and_sets: true,
        drop_host_tag: true,
        metric_names: Some(metric_names(get)),
    };
    debug!(
        "datadog-init: DogStatsD listening on {}:{}",
        config.host, config.port
    );
    let listener = DogStatsD::new(&config, handle, tokio_util::sync::CancellationToken::new())
        .await
        .with_go_options(go_message_options(get));
    tokio::spawn(listener.spin());
}

/// Go's aggregator adds gauge `datadog.agent.running` and service check `datadog.agent.up`
/// (no tags, no host) to every flush.
#[derive(Clone)]
struct Heartbeat {
    client: reqwest::Client,
    /// Check run URL and API key, per endpoint.
    targets: Vec<(String, String)>,
}

impl Heartbeat {
    /// Stamped with the flush time, tagged with Go's agent version.
    fn running() -> Series {
        Series::agent_gauge(
            "datadog.agent.running",
            1.0,
            now_secs(),
            vec![format!("version:{}", crate::core::GO_AGENT_VERSION)],
            "System",
            // Go's origin product for the agent's own metrics.
            10,
        )
    }

    async fn send_up(&self) {
        let body = format!(
            r#"[{{"check":"datadog.agent.up","host_name":"","timestamp":{},"status":0,"message":"","tags":null}}]"#,
            now_secs()
        );
        for (url, key) in &self.targets {
            let sent = self
                .client
                .post(url)
                .header("DD-API-KEY", key)
                .header("Content-Type", "application/json")
                .body(body.clone())
                .send()
                .await;
            if let Err(e) = sent {
                debug!("datadog-init: datadog.agent.up not sent: {e}");
            }
        }
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Go's serverless DogStatsD source (`GetDefaultMetricSource`), from which variables are set:
/// custom and `runtime.` origins for Cloud Run, Container Apps, App Service, else the generic
/// serverless origin.
fn dogstatsd_origins(set: &impl Fn(&str) -> bool) -> FixedOrigins {
    let category = if set("K_SERVICE") {
        36
    } else if set("CONTAINER_APP_NAME") {
        37
    } else if set("WEBSITE_STACK") {
        35
    } else {
        let generic = Origin {
            origin_product: 1,
            ..Default::default()
        };
        return FixedOrigins {
            custom: generic.clone(),
            runtime: generic,
        };
    };
    let origin = |service| Origin {
        origin_product: 1,
        origin_category: category,
        origin_service: service,
        ..Default::default()
    };
    FixedOrigins {
        custom: origin(472),
        runtime: origin(474),
    }
}

/// Go's `histogram_aggregates` and `histogram_percentiles` (space-separated lists).
fn histogram_config(get: &impl Fn(&str) -> Option<String>) -> HistogramConfig {
    let list = |k: &str| get(k).map(|v| v.split_whitespace().map(String::from).collect());
    HistogramConfig::new(
        list("DD_HISTOGRAM_AGGREGATES"),
        list("DD_HISTOGRAM_PERCENTILES"),
    )
}

/// Go's `dogstatsd_eol_required` (only `udp` applies here) and
/// `histogram_copy_to_distribution(_prefix)`.
fn go_message_options(get: &impl Fn(&str) -> Option<String>) -> GoMessageOptions {
    GoMessageOptions {
        eol_required_udp: get("DD_DOGSTATSD_EOL_REQUIRED")
            .is_some_and(|v| v.split_whitespace().any(|t| t == "udp")),
        histogram_copy_prefix: parse_bool(get("DD_HISTOGRAM_COPY_TO_DISTRIBUTION").as_deref())
            .then(|| get("DD_HISTOGRAM_COPY_TO_DISTRIBUTION_PREFIX").unwrap_or_default()),
    }
}

/// Go's main endpoint as written in the config, which `additional_endpoints` entries are
/// merged into: `dd_url`, else `https://app.<site>`.
fn go_main_url(get: &impl Fn(&str) -> Option<String>) -> String {
    let non_empty = |k: &str| get(k).filter(|v| !v.is_empty());
    non_empty("DD_DD_URL")
        .or_else(|| non_empty("DD_URL"))
        .unwrap_or_else(|| {
            let site = non_empty("DD_SITE").unwrap_or_else(|| DEFAULT_SITE.to_string());
            format!("https://app.{}", site.trim())
        })
}

/// Go's `GetMultipleEndpoints`: the main endpoint (`None`) with its key, then each
/// `additional_endpoints` URL (a JSON object of URL to keys) with its trimmed, non-empty keys.
/// A URL equal to the main one adds its keys to it. Keys are deduplicated per URL.
fn endpoints(
    main_key: &str,
    main_url: &str,
    additional: Option<&str>,
) -> Vec<(Option<String>, String)> {
    let additional: std::collections::BTreeMap<String, Vec<String>> = additional
        .filter(|v| !v.trim().is_empty())
        .and_then(|v| {
            serde_json::from_str(v)
                .inspect_err(|e| error!("datadog-init: DD_ADDITIONAL_ENDPOINTS not read: {e}"))
                .ok()
        })
        .unwrap_or_default();
    let mut per_url: Vec<(Option<String>, Vec<String>)> = vec![(None, vec![main_key.to_string()])];
    for (url, keys) in additional {
        let keys = keys
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        if url == main_url {
            per_url[0].1.extend(keys);
        } else {
            let keys: Vec<String> = keys.collect();
            if !keys.is_empty() {
                per_url.push((Some(url), keys));
            }
        }
    }
    let mut out = Vec::new();
    for (url, keys) in per_url {
        let mut seen = Vec::new();
        for key in keys {
            if !seen.contains(&key) {
                seen.push(key.clone());
                out.push((url.clone(), key));
            }
        }
    }
    out
}

/// An endpoint's URL prefix. Go puts its version in Datadog's `app.` hosts
/// (`AddAgentVersionToDomain`); other URLs are used as given.
fn agent_url_prefix(url: &str) -> Result<MetricsIntakeUrlPrefix, Box<dyn std::error::Error>> {
    let re = regex::Regex::new(
        r"^(https?://)app((?:\.mrf)?\.(?:[a-z]{2,}\d{1,2}\.)?(?:datad(?:oghq|0g)\.(?:com|eu)|ddog-gov\.com)\.?(?::\d+)?(?:/.*)?)$",
    )?;
    let version = crate::core::GO_AGENT_VERSION.replace('.', "-");
    let url = re
        .replace(url, format!("${{1}}{version}-app.agent${{2}}"))
        .into_owned();
    Ok(MetricsIntakeUrlPrefix::new(
        None,
        MetricsIntakeUrlPrefixOverride::maybe_new(None, Some(DdDdUrl::new(url)?)),
    )?)
}

/// Go's DogStatsD extra tags: `DD_DOGSTATSD_TAGS` (space-separated, as given) plus the agent's
/// DogStatsD tag set, comma-joined.
fn dogstatsd_tags(user: Option<&str>, agent: &HashMap<String, String>) -> String {
    let mut all: Vec<String> = user
        .unwrap_or_default()
        .split_whitespace()
        .map(String::from)
        .collect();
    all.extend(agent.iter().map(|(k, v)| format!("{k}:{v}")));
    all.join(",")
}

/// Go's main endpoint as the forwarder uses it: `DD_DD_URL` (or `DD_URL`), else
/// `https://app.<DD_SITE>`, with Go's version in Datadog `app.` hosts.
pub(crate) fn intake_url_prefix(
    get: &impl Fn(&str) -> Option<String>,
) -> Result<MetricsIntakeUrlPrefix, Box<dyn std::error::Error>> {
    agent_url_prefix(&go_main_url(get))
}

/// Go's namespace, namespace exclusions and metric filter list. Lists are space-separated; an
/// empty variable counts as unset. `DD_STATSD_METRIC_BLOCKLIST*` are the filter list's old names.
fn metric_names(get: &impl Fn(&str) -> Option<String>) -> MetricNameRules {
    let non_empty = |k: &str| get(k).filter(|v| !v.trim().is_empty());
    let list = |v: String| v.split_whitespace().map(String::from).collect::<Vec<_>>();
    let exclusions = non_empty("DD_STATSD_METRIC_NAMESPACE_BLACKLIST")
        .map(list)
        .unwrap_or_else(|| {
            DEFAULT_NAMESPACE_EXCLUSIONS
                .iter()
                .map(|s| s.to_string())
                .collect()
        });
    let filter = non_empty("DD_METRIC_FILTERLIST")
        .or_else(|| non_empty("DD_STATSD_METRIC_BLOCKLIST"))
        .map(list)
        .unwrap_or_default();
    let match_prefix = non_empty("DD_METRIC_FILTERLIST_MATCH_PREFIX")
        .or_else(|| non_empty("DD_STATSD_METRIC_BLOCKLIST_MATCH_PREFIX"));
    MetricNameRules::new(
        &get("DD_STATSD_METRIC_NAMESPACE").unwrap_or_default(),
        exclusions,
        &filter,
        parse_bool(match_prefix.as_deref()),
    )
    .with_prefix_rules(&prefix_rules(get("DD_METRIC_FILTERLIST_PREFIX").as_deref()))
}

/// Go's `metric_filterlist_prefix`: a JSON list of rules; anything unreadable means none.
fn prefix_rules(value: Option<&str>) -> Vec<PrefixRule> {
    value
        .filter(|v| !v.trim().is_empty())
        .and_then(|v| {
            serde_json::from_str(v)
                .inspect_err(|e| {
                    error!("error loading metric_filterlist_prefix configuration: {e}")
                })
                .ok()
        })
        .unwrap_or_default()
}

/// Go listens on every interface with non-local traffic on, else on `DD_BIND_HOST` (default
/// `localhost`). Go resolves `localhost` to its IPv4 address for UDP.
fn bind_host(non_local_traffic: bool, bind_host: Option<&str>) -> String {
    match bind_host {
        _ if non_local_traffic => "0.0.0.0",
        None | Some("") | Some("localhost") => "127.0.0.1",
        Some(host) => host,
    }
    .to_string()
}

fn parse_port(value: Option<&str>) -> u16 {
    value
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// Go's `strconv.ParseBool`; anything else is false.
pub(crate) fn parse_bool(value: Option<&str>) -> bool {
    matches!(value, Some("1" | "t" | "T" | "true" | "TRUE" | "True"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_host_follows_go() {
        let cases = [
            (false, None, "127.0.0.1"),
            (false, Some("localhost"), "127.0.0.1"),
            (false, Some("10.0.0.5"), "10.0.0.5"),
            (true, None, "0.0.0.0"),
            (true, Some("10.0.0.5"), "0.0.0.0"),
        ];
        for (non_local, host, want) in cases {
            assert_eq!(bind_host(non_local, host), want, "{non_local} {host:?}");
        }
    }

    #[test]
    fn settings() {
        let ports = [(None, 8125), (Some("8135"), 8135), (Some("x"), 8125)];
        for (value, want) in ports {
            assert_eq!(parse_port(value), want, "{value:?}");
        }
        let bools = [
            (None, false),
            (Some("true"), true),
            (Some("1"), true),
            (Some("yes"), false),
        ];
        for (value, want) in bools {
            assert_eq!(parse_bool(value), want, "{value:?}");
        }
    }

    #[test]
    fn metric_names_from_env() {
        type Case<'a> = (&'a [(&'a str, &'a str)], &'a str, Option<&'a str>);
        let cases: [Case; 6] = [
            (
                &[("DD_STATSD_METRIC_NAMESPACE", "ns")],
                "jvm.x",
                Some("jvm.x"),
            ),
            (
                &[
                    ("DD_STATSD_METRIC_NAMESPACE", "ns"),
                    ("DD_STATSD_METRIC_NAMESPACE_BLACKLIST", "keep. other"),
                ],
                "jvm.x",
                Some("ns.jvm.x"),
            ),
            (&[("DD_METRIC_FILTERLIST", "a b")], "b", None),
            (&[("DD_STATSD_METRIC_BLOCKLIST", "b")], "b", None),
            (
                &[
                    ("DD_METRIC_FILTERLIST", "a"),
                    ("DD_STATSD_METRIC_BLOCKLIST", "b"),
                ],
                "b",
                Some("b"),
            ),
            (
                &[
                    ("DD_METRIC_FILTERLIST", "a"),
                    ("DD_METRIC_FILTERLIST_MATCH_PREFIX", "true"),
                ],
                "ab",
                None,
            ),
        ];
        for (vars, name, want) in cases {
            let get = |k: &str| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            };
            assert_eq!(metric_names(&get).apply(name).as_deref(), want, "{vars:?}");
        }
    }

    #[test]
    fn dogstatsd_origins_follow_go() {
        // (variables set, custom (category, service), runtime service)
        type Case<'a> = (&'a [&'a str], (u32, u32), u32);
        let cases: [Case; 5] = [
            (&["CONTAINER_APP_NAME"], (37, 472), 474),
            (&["K_SERVICE", "CONTAINER_APP_NAME"], (36, 472), 474),
            (&["WEBSITE_STACK"], (35, 472), 474),
            (&["CLOUD_RUN_JOB"], (0, 0), 0),
            (&[], (0, 0), 0),
        ];
        for (vars, (category, service), runtime) in cases {
            let o = dogstatsd_origins(&|k: &str| vars.contains(&k));
            assert_eq!(o.custom.origin_product, 1, "{vars:?}");
            assert_eq!(
                (o.custom.origin_category, o.custom.origin_service),
                (category, service),
                "{vars:?}"
            );
            assert_eq!(o.runtime.origin_service, runtime, "{vars:?}");
        }
    }

    #[test]
    fn endpoints_follow_go() {
        let main = "http://fakeintake:80";
        let s = |u: Option<&str>, k: &str| (u.map(String::from), k.to_string());
        // (main key, DD_ADDITIONAL_ENDPOINTS) -> endpoints
        type Case<'a> = (&'a str, Option<&'a str>, Vec<(Option<String>, String)>);
        let cases: [Case; 5] = [
            ("k", None, vec![s(None, "k")]),
            ("", Some("not json"), vec![s(None, "")]),
            (
                "k",
                Some(r#"{"http://fakeintake:80":["k2"," k ",""]}"#),
                vec![s(None, "k"), s(None, "k2")],
            ),
            (
                "k",
                Some(r#"{"https://app.datadoghq.eu":["e1","e1"],"https://x":[" "]}"#),
                vec![s(None, "k"), s(Some("https://app.datadoghq.eu"), "e1")],
            ),
            ("", Some(""), vec![s(None, "")]),
        ];
        for (key, additional, want) in cases {
            assert_eq!(endpoints(key, main, additional), want, "{additional:?}");
        }
    }

    #[test]
    fn agent_url_prefix_adds_go_version_to_datadog_hosts() {
        let cases = [
            (
                "https://app.datadoghq.eu",
                "https://7-86-1-app.agent.datadoghq.eu",
            ),
            (
                "https://app.us3.datadoghq.com",
                "https://7-86-1-app.agent.us3.datadoghq.com",
            ),
            ("https://api.datadoghq.com", "https://api.datadoghq.com"),
            ("http://fakeintake:80", "http://fakeintake:80"),
        ];
        for (url, want) in cases {
            assert_eq!(agent_url_prefix(url).unwrap().to_string(), want, "{url}");
        }
    }

    #[test]
    fn go_message_options_from_env() {
        // (variables) -> (eol udp, copy prefix)
        type Case<'a> = (&'a [(&'a str, &'a str)], bool, Option<&'a str>);
        let cases: [Case; 4] = [
            (&[], false, None),
            (&[("DD_DOGSTATSD_EOL_REQUIRED", "uds udp")], true, None),
            (
                &[("DD_HISTOGRAM_COPY_TO_DISTRIBUTION", "true")],
                false,
                Some(""),
            ),
            (
                &[
                    ("DD_HISTOGRAM_COPY_TO_DISTRIBUTION", "false"),
                    ("DD_HISTOGRAM_COPY_TO_DISTRIBUTION_PREFIX", "d."),
                ],
                false,
                None,
            ),
        ];
        for (vars, eol, prefix) in cases {
            let get = |k: &str| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            };
            let got = go_message_options(&get);
            assert_eq!(
                (got.eol_required_udp, got.histogram_copy_prefix.as_deref()),
                (eol, prefix),
                "{vars:?}"
            );
        }
    }

    #[test]
    fn prefix_rules_read_go_json() {
        let cases = [
            (None, 0),
            (Some("not json"), 0),
            (
                Some(r#"[{"prefix":"a.","except_prefix":["a.b"]},{"except_exact":["x"]}]"#),
                2,
            ),
        ];
        for (value, want) in cases {
            assert_eq!(prefix_rules(value).len(), want, "{value:?}");
        }
    }

    #[test]
    fn dogstatsd_tags_add_user_tags() {
        let agent = HashMap::from([("env".to_string(), "prod".to_string())]);
        let cases = [
            (None, "env:prod"),
            (Some(""), "env:prod"),
            (Some("dsd:tag  Team:A"), "dsd:tag,Team:A,env:prod"),
        ];
        for (user, want) in cases {
            assert_eq!(dogstatsd_tags(user, &agent), want, "{user:?}");
        }
    }

    #[test]
    fn intake_url() {
        let cases: [(&[(&str, &str)], &str); 3] = [
            (&[], "https://7-86-1-app.agent.datadoghq.com"),
            (
                &[("DD_SITE", "datadoghq.eu")],
                "https://7-86-1-app.agent.datadoghq.eu",
            ),
            (
                &[
                    ("DD_SITE", "datadoghq.eu"),
                    ("DD_DD_URL", "http://fakeintake:80"),
                ],
                "http://fakeintake:80",
            ),
        ];
        for (vars, want) in cases {
            let get = |k: &str| {
                vars.iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| v.to_string())
            };
            assert_eq!(
                intake_url_prefix(&get).unwrap().to_string(),
                want,
                "{vars:?}"
            );
        }
    }
}
