// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The agent's own metrics, like Go's `ServerlessMetricAgent` and enhanced-metrics collector:
//! start and shutdown distributions, and a usage gauge every 3 s.

use std::collections::HashMap;
use std::time::Duration;

use dogstatsd::aggregator::AggregatorHandle;
use dogstatsd::metric::{Metric, MetricValue, SortedTags};
use tokio::task::JoinHandle;
use tracing::{debug, error};

use crate::tags::MetricTags;
use crate::workload::MetricNames;

/// Go's enhanced-metrics collection interval.
const USAGE_INTERVAL: Duration = Duration::from_secs(3);

pub struct Enhanced {
    handle: AggregatorHandle,
    names: MetricNames,
    enhanced: Option<SortedTags>,
    legacy: Option<SortedTags>,
    usage: Option<SortedTags>,
    usage_loop: JoinHandle<()>,
}

impl Enhanced {
    /// Sends the start metrics and starts the usage loop. `handle` is an aggregator with no
    /// tags of its own.
    pub fn start(handle: AggregatorHandle, names: MetricNames, tags: &MetricTags) -> Enhanced {
        let enhanced = sorted_tags(&tags.enhanced);
        let legacy = sorted_tags(&tags.dogstatsd);
        let usage = sorted_tags(&tags.usage);
        let e = Enhanced {
            usage_loop: tokio::spawn(usage_loop(
                handle.clone(),
                names.usage.clone(),
                usage.clone(),
            )),
            handle,
            names,
            enhanced,
            legacy,
            usage,
        };
        e.send_distributions(&e.names.start);
        e
    }

    /// Sends the shutdown metrics and one last usage gauge (Go's `Shutdown` then the
    /// collector's `Stop`).
    pub fn shutdown(&self) {
        self.usage_loop.abort();
        self.send_distributions(&self.names.shutdown);
        send(
            &self.handle,
            &self.names.usage,
            MetricValue::gauge(1.0),
            &self.usage,
        );
    }

    /// The first name gets the enhanced tags, the legacy name the DogStatsD tags.
    fn send_distributions(&self, names: &[String]) {
        for (i, name) in names.iter().enumerate() {
            let tags = if i == 0 { &self.enhanced } else { &self.legacy };
            send(&self.handle, name, MetricValue::distribution(1.0), tags);
        }
    }
}

async fn usage_loop(handle: AggregatorHandle, name: String, tags: Option<SortedTags>) {
    let mut ticks = tokio::time::interval(USAGE_INTERVAL);
    loop {
        ticks.tick().await;
        send(&handle, &name, MetricValue::gauge(1.0), &tags);
    }
}

fn send(handle: &AggregatorHandle, name: &str, value: MetricValue, tags: &Option<SortedTags>) {
    let metric = Metric::new(name.into(), value, tags.clone(), None);
    if let Err(e) = handle.insert_batch(vec![metric]) {
        error!("datadog-init: could not add metric {name}: {e}");
    }
}

fn sorted_tags(tags: &HashMap<String, String>) -> Option<SortedTags> {
    let joined: Vec<String> = tags.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    SortedTags::parse(&joined.join(","))
        .inspect_err(|e| debug!("datadog-init: bad metric tags: {e:?}"))
        .ok()
}

/// Go reads `DD_ENHANCED_METRICS_ENABLED` (setting `enhanced_metrics`) as a bool: on by default, and off for any value
/// it can't parse. An empty value counts as unset.
pub fn enabled(value: Option<&str>) -> bool {
    match value {
        None | Some("") => true,
        Some(v) => matches!(v, "1" | "t" | "T" | "true" | "TRUE" | "True"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn enabled() {
        let cases = [
            (None, true),
            (Some(""), true),
            (Some("false"), false),
            (Some("0"), false),
            (Some("yes"), false),
            (Some("True"), true),
        ];
        for (value, want) in cases {
            assert_eq!(super::enabled(value), want, "{value:?}");
        }
    }
}
