// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The agent's own metrics, like Go's `ServerlessMetricAgent` and enhanced-metrics collector:
//! start and shutdown distributions, and a usage gauge and CPU metrics every 3 s.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dogstatsd::aggregator::AggregatorHandle;
use dogstatsd::metric::{Metric, MetricValue, SortedTags};
use tokio::task::JoinHandle;
use tracing::{debug, error, warn};

use crate::cgroup::{self, Cgroup};
use crate::tags::MetricTags;
use crate::workload::{JOB_TASK_PREFIX, MetricNames};

/// Go's enhanced-metrics collection interval.
const COLLECT_INTERVAL: Duration = Duration::from_secs(3);

pub struct Enhanced {
    handle: AggregatorHandle,
    names: MetricNames,
    enhanced: Option<SortedTags>,
    legacy: Option<SortedTags>,
    /// Cloud Run jobs: `task.ended` gets the enhanced tags plus `succeeded`.
    ended: [Option<SortedTags>; 2],
    started: Instant,
    collector: Option<(Arc<Mutex<Collector>>, JoinHandle<()>)>,
}

impl Enhanced {
    /// Sends the start metrics and starts the collector. `handle` is an aggregator with no
    /// tags of its own. Like Go, the collector (usage included) doesn't start without cgroups.
    pub fn start(handle: AggregatorHandle, names: MetricNames, tags: &MetricTags) -> Enhanced {
        let started = Instant::now();
        let enhanced = sorted_tags(&tags.enhanced);
        let ended = ["true", "false"].map(|succeeded| {
            let mut t = tags.enhanced.clone();
            t.insert("succeeded".to_string(), succeeded.to_string());
            sorted_tags(&t)
        });
        let read = |p: &str| std::fs::read_to_string(p).ok();
        let collector = match Cgroup::detect(&read) {
            Some(cgroup) => {
                let c = Arc::new(Mutex::new(Collector {
                    handle: handle.clone(),
                    usage_name: names.usage.clone(),
                    cpu_usage_name: names.cpu_usage.clone(),
                    cpu_limit_name: names.cpu_limit.clone(),
                    usage_tags: sorted_tags(&tags.usage),
                    tags: enhanced.clone(),
                    host_cpus: cgroup::host_cpus(&read),
                    cgroup,
                    previous: None,
                }));
                Some((c.clone(), tokio::spawn(collect_loop(c))))
            }
            None => {
                warn!("Failed to initialize enhanced metrics collector: no cgroups found");
                None
            }
        };
        let e = Enhanced {
            handle,
            names,
            enhanced,
            legacy: sorted_tags(&tags.dogstatsd),
            ended,
            started,
            collector,
        };
        e.send_distributions(&e.names.start);
        e
    }

    /// Sends the shutdown metrics, then the collector's last sample (Go's `Shutdown` then the
    /// collector's `Stop`). `exit_code` is the app's, for the Cloud Run jobs task metrics.
    pub fn shutdown(&self, exit_code: i32) {
        if let Some((_, task)) = &self.collector {
            task.abort();
        }
        self.send_distributions(&self.names.shutdown);
        if self.names.job_task {
            // Go's `CloudRunJobs.Shutdown`: whole milliseconds since start, then the outcome.
            let ms = self.started.elapsed().as_millis() as f64;
            let duration = format!("{JOB_TASK_PREFIX}duration");
            send(
                &self.handle,
                &duration,
                MetricValue::distribution(ms),
                &self.enhanced,
            );
            let ended = &self.ended[usize::from(exit_code != 0)];
            let name = format!("{JOB_TASK_PREFIX}ended");
            send(&self.handle, &name, MetricValue::distribution(1.0), ended);
        }
        if let Some((c, _)) = &self.collector
            && let Ok(mut c) = c.lock()
        {
            c.collect();
        }
    }

    /// The first name gets the enhanced tags, the legacy name the DogStatsD tags.
    fn send_distributions(&self, names: &[String]) {
        for (i, name) in names.iter().enumerate() {
            let tags = if i == 0 { &self.enhanced } else { &self.legacy };
            send(&self.handle, name, MetricValue::distribution(1.0), tags);
        }
    }
}

/// Go's enhanced-metrics collector: every 3 s, the usage gauge, then CPU usage and limit.
struct Collector {
    handle: AggregatorHandle,
    usage_name: String,
    cpu_usage_name: String,
    cpu_limit_name: String,
    usage_tags: Option<SortedTags>,
    tags: Option<SortedTags>,
    cgroup: Cgroup,
    host_cpus: u64,
    /// The last CPU total and when it was read.
    previous: Option<(Option<u64>, Instant)>,
}

impl Collector {
    fn collect(&mut self) {
        let now = Instant::now();
        let gauge = MetricValue::gauge(1.0);
        send(&self.handle, &self.usage_name, gauge, &self.usage_tags);
        let read = |p: &str| std::fs::read_to_string(p).ok();
        let Some(stats) = self.cgroup.cpu_stats(&read) else {
            return;
        };
        let (previous, elapsed) = match self.previous {
            Some((total, at)) => (total, now.duration_since(at).as_secs_f64()),
            None => (None, 0.0),
        };
        self.previous = Some((stats.total, now));
        if let Some(usage) = cgroup::cpu_usage(stats.total, previous, elapsed) {
            let value = MetricValue::distribution(usage);
            send(&self.handle, &self.cpu_usage_name, value, &self.tags);
        }
        let limit = cgroup::cpu_limit(&stats, self.host_cpus);
        let value = MetricValue::distribution(limit);
        send(&self.handle, &self.cpu_limit_name, value, &self.tags);
    }
}

async fn collect_loop(collector: Arc<Mutex<Collector>>) {
    let mut ticks = tokio::time::interval(COLLECT_INTERVAL);
    loop {
        ticks.tick().await;
        if let Ok(mut c) = collector.lock() {
            c.collect();
        }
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
