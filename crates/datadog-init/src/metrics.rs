// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! DogStatsD: a UDP listener, the aggregator, and a flusher that sends closed 10 s buckets every
//! 3 s and everything on exit, uncompressed, in the Go Agent's payload format.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use datadog_fips::reqwest_adapter::create_reqwest_client_builder;
use dogstatsd::{
    aggregator::{AggregatorHandle, AggregatorService},
    api_key::ApiKeyFactory,
    constants::CONTEXTS,
    datadog::{
        DdDdUrl, DdUrl, MetricsIntakeUrlPrefix, MetricsIntakeUrlPrefixOverride, RetryStrategy,
        SeriesFormat, Site,
    },
    dogstatsd::{DogStatsD, DogStatsDConfig},
    flusher::{Flusher, FlusherConfig},
    metric::{EMPTY_TAGS, SortedTags},
    metric_name::{DEFAULT_NAMESPACE_EXCLUSIONS, MetricNameRules},
};

use crate::enhanced::{self, Enhanced};
use crate::tags::MetricTags;
use crate::workload::MetricNames;
use tracing::{debug, error};

const DEFAULT_PORT: u16 = 8125;
const DEFAULT_SITE: &str = "datadoghq.com";
/// Go: the demultiplexer's periodic flush.
const FLUSH_INTERVAL: Duration = Duration::from_secs(3);
/// Go's forwarder HTTP timeout.
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// Go bounds the final flush by the aggregator stop (2 s) plus the forwarder stop (3 s).
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Metrics {
    flushers: Vec<Flusher>,
    enhanced: Option<Enhanced>,
    heartbeat: Heartbeat,
}

impl Metrics {
    /// Starts DogStatsD and the periodic flush in the background.
    /// DogStatsD metrics get the agent's DogStatsD tags; the agent's own metrics (when
    /// `DD_ENHANCED_METRICS_ENABLED` allows) go through a second aggregator with no tags of its own.
    pub async fn start(
        api_key: &str,
        names: MetricNames,
        tags: &MetricTags,
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Metrics, Box<dyn std::error::Error>> {
        let dogstatsd_tags = SortedTags::parse(&dogstatsd_tags(
            get("DD_DOGSTATSD_TAGS").as_deref(),
            &tags.dogstatsd,
        ))
        .unwrap_or(EMPTY_TAGS);
        let (service, handle) = AggregatorService::new(dogstatsd_tags, CONTEXTS)?;
        tokio::spawn(service.run());

        let client =
            crate::proxy::apply(create_reqwest_client_builder()?.timeout(HTTP_TIMEOUT), &get)?;
        let api_key_factory = Arc::new(ApiKeyFactory::new(api_key));
        let intake = intake_url_prefix(&get)?;
        let client = client.build()?;
        let new_flusher = |aggregator_handle| {
            Flusher::new(FlusherConfig {
                api_key_factory: api_key_factory.clone(),
                aggregator_handle,
                metrics_intake_url_prefix: intake.clone(),
                client: client.clone(),
                retry_strategy: RetryStrategy::LinearBackoff(3, 1),
                compression_level: None,
                series_format: SeriesFormat::Protobuf,
            })
        };
        let (service, own) = AggregatorService::new(EMPTY_TAGS, CONTEXTS)?;
        tokio::spawn(service.run());
        let flushers = vec![new_flusher(handle.clone()), new_flusher(own.clone())];
        let heartbeat = Heartbeat {
            handle: own.clone(),
            client: client.clone(),
            url: format!("{intake}/api/v1/check_run"),
            api_key: api_key.to_string(),
        };
        if let Some(endpoint) =
            get("DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_ENDPOINT").filter(|e| !e.is_empty())
        {
            let port = get("DD_APM_RECEIVER_PORT")
                .and_then(|p| p.parse().ok())
                .unwrap_or(8126);
            crate::otlp::start(endpoint, own.clone(), port);
        }
        let enhanced = enhanced::enabled(get("DD_ENHANCED_METRICS_ENABLED").as_deref())
            .then(|| Enhanced::start(own, names, tags));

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
            metric_names: Some(metric_names(&get)),
        };
        debug!(
            "datadog-init: DogStatsD listening on {}:{}",
            config.host, config.port
        );
        let listener =
            DogStatsD::new(&config, handle, tokio_util::sync::CancellationToken::new()).await;
        tokio::spawn(listener.spin());

        let periodic = flushers.clone();
        let beat = heartbeat.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(FLUSH_INTERVAL);
            ticks.tick().await;
            loop {
                ticks.tick().await;
                beat.add_running();
                let closed = async {
                    for f in &periodic {
                        f.flush_closed_buckets().await;
                    }
                };
                tokio::join!(closed, beat.send_up());
            }
        });
        Ok(Metrics {
            flushers,
            enhanced,
            heartbeat,
        })
    }

    /// Sends the agent's shutdown metrics (`exit_code` is the app's), then every metric.
    pub async fn shutdown(&self, exit_code: i32) {
        if let Some(e) = &self.enhanced {
            e.shutdown(exit_code);
        }
        self.flush().await;
    }

    /// Sends every metric, including the current bucket.
    pub async fn flush(&self) {
        self.heartbeat.add_running();
        let all = async {
            for f in &self.flushers {
                f.flush().await;
            }
        };
        let both = async { tokio::join!(all, self.heartbeat.send_up()) };
        if tokio::time::timeout(SHUTDOWN_FLUSH_TIMEOUT, both)
            .await
            .is_err()
        {
            error!("datadog-init: metrics flush timed out");
        }
    }
}

/// Go's aggregator adds gauge `datadog.agent.running` (tag `version:`) and service check
/// `datadog.agent.up` (no tags, no host) to every flush.
#[derive(Clone)]
struct Heartbeat {
    handle: AggregatorHandle,
    client: reqwest::Client,
    url: String,
    api_key: String,
}

impl Heartbeat {
    /// The gauge goes through the aggregator, so it is sent with its 10 s bucket.
    fn add_running(&self) {
        let line = concat!(
            "datadog.agent.running:1|g|#version:",
            env!("CARGO_PKG_VERSION")
        );
        match dogstatsd::metric::parse(line) {
            Ok(m) => {
                if let Err(e) = self.handle.insert_batch(vec![m]) {
                    debug!("datadog-init: datadog.agent.running not added: {e}");
                }
            }
            Err(e) => debug!("datadog-init: datadog.agent.running not parsed: {e}"),
        }
    }

    async fn send_up(&self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let body = format!(
            r#"[{{"check":"datadog.agent.up","host_name":"","timestamp":{now},"status":0,"message":"","tags":null}}]"#
        );
        let sent = self
            .client
            .post(&self.url)
            .header("DD-API-KEY", &self.api_key)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await;
        if let Err(e) = sent {
            debug!("datadog-init: datadog.agent.up not sent: {e}");
        }
    }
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

/// `DD_DD_URL` (or `DD_URL`) beats `DD_SITE`.
pub(crate) fn intake_url_prefix(
    get: &impl Fn(&str) -> Option<String>,
) -> Result<MetricsIntakeUrlPrefix, Box<dyn std::error::Error>> {
    let non_empty = |k: &str| get(k).filter(|v| !v.is_empty());
    let dd_url = non_empty("DD_URL").map(DdUrl::new).transpose()?;
    let dd_dd_url = non_empty("DD_DD_URL").map(DdDdUrl::new).transpose()?;
    let site = Site::new(non_empty("DD_SITE").unwrap_or_else(|| DEFAULT_SITE.to_string()))?;
    Ok(MetricsIntakeUrlPrefix::new(
        Some(site),
        MetricsIntakeUrlPrefixOverride::maybe_new(dd_url, dd_dd_url),
    )?)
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
            (&[], "https://api.datadoghq.com"),
            (&[("DD_SITE", "datadoghq.eu")], "https://api.datadoghq.eu"),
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
