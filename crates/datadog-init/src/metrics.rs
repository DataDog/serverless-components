// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! DogStatsD: a UDP listener, the aggregator, and a flusher that sends closed 10 s buckets every
//! 3 s and everything on exit, uncompressed, in the Go Agent's payload format.

use std::sync::Arc;
use std::time::Duration;

use datadog_fips::reqwest_adapter::create_reqwest_client_builder;
use dogstatsd::{
    aggregator::AggregatorService,
    api_key::ApiKeyFactory,
    constants::CONTEXTS,
    datadog::{
        DdDdUrl, DdUrl, MetricsIntakeUrlPrefix, MetricsIntakeUrlPrefixOverride, RetryStrategy,
        SeriesFormat, Site,
    },
    dogstatsd::{DogStatsD, DogStatsDConfig},
    flusher::{Flusher, FlusherConfig},
    metric::{EMPTY_TAGS, SortedTags},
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
}

impl Metrics {
    /// Starts DogStatsD and the periodic flush in the background.
    /// DogStatsD metrics get the agent's DogStatsD tags; the agent's own metrics (when
    /// `DD_ENHANCED_METRICS` allows) go through a second aggregator with no tags of its own.
    pub async fn start(
        api_key: &str,
        names: MetricNames,
        tags: &MetricTags,
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Metrics, Box<dyn std::error::Error>> {
        let dogstatsd_tags = SortedTags::parse(
            &tags
                .dogstatsd
                .iter()
                .map(|(k, v)| format!("{k}:{v}"))
                .collect::<Vec<_>>()
                .join(","),
        )
        .unwrap_or(EMPTY_TAGS);
        let (service, handle) = AggregatorService::new(dogstatsd_tags, CONTEXTS)?;
        tokio::spawn(service.run());

        let mut client = create_reqwest_client_builder()?.timeout(HTTP_TIMEOUT);
        if let Some(proxy) = get("DD_PROXY_HTTPS").filter(|p| !p.is_empty()) {
            client = client.proxy(reqwest::Proxy::https(proxy)?);
        }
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
        let mut flushers = vec![new_flusher(handle.clone())];
        let mut enhanced = None;
        if enhanced::enabled(get("DD_ENHANCED_METRICS").as_deref()) {
            let (service, own) = AggregatorService::new(EMPTY_TAGS, CONTEXTS)?;
            tokio::spawn(service.run());
            flushers.push(new_flusher(own.clone()));
            enhanced = Some(Enhanced::start(own, names, tags));
        }

        let config = DogStatsDConfig {
            host: bind_host(
                parse_bool(get("DD_DOGSTATSD_NON_LOCAL_TRAFFIC").as_deref()),
                get("DD_BIND_HOST").as_deref(),
            ),
            port: parse_port(get("DD_DOGSTATSD_PORT").as_deref()),
            metric_namespace: get("DD_STATSD_METRIC_NAMESPACE")
                .and_then(|ns| dogstatsd::util::parse_metric_namespace(&ns)),
            so_rcvbuf: get("DD_DOGSTATSD_SO_RCVBUF").and_then(|v| v.parse().ok()),
            buffer_size: get("DD_DOGSTATSD_BUFFER_SIZE").and_then(|v| v.parse().ok()),
            queue_size: None,
            histograms_and_sets: true,
            drop_host_tag: true,
        };
        debug!(
            "datadog-init: DogStatsD listening on {}:{}",
            config.host, config.port
        );
        let listener =
            DogStatsD::new(&config, handle, tokio_util::sync::CancellationToken::new()).await;
        tokio::spawn(listener.spin());

        let periodic = flushers.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(FLUSH_INTERVAL);
            ticks.tick().await;
            loop {
                ticks.tick().await;
                for f in &periodic {
                    f.flush_closed_buckets().await;
                }
            }
        });
        Ok(Metrics { flushers, enhanced })
    }

    /// Sends the agent's shutdown metrics, then every metric.
    pub async fn shutdown(&self) {
        if let Some(e) = &self.enhanced {
            e.shutdown();
        }
        self.flush().await;
    }

    /// Sends every metric, including the current bucket.
    pub async fn flush(&self) {
        let all = async {
            for f in &self.flushers {
                f.flush().await;
            }
        };
        if tokio::time::timeout(SHUTDOWN_FLUSH_TIMEOUT, all)
            .await
            .is_err()
        {
            error!("datadog-init: metrics flush timed out");
        }
    }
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
