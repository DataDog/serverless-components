// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Business logic shared by every workload. Today: the trace agent.

use std::sync::Arc;
use std::time::Duration;

use datadog_trace_agent::{
    aggregator::TraceAggregator,
    config::{Config, Tags},
    env_verifier, mini_agent, proxy_flusher,
    stats_concentrator_service::StatsConcentratorService,
    stats_flusher, stats_processor,
    trace_flusher::{ServerlessTraceFlusher, TraceFlusher},
    trace_processor::{self, SpanModifier},
};
use libdd_trace_utils::trace_utils::EnvironmentType;
use tokio::sync::Mutex;
use tracing::{error, warn};

use crate::workload::Workload;

/// The trace-agent version Go serverless-init 1.13.0 reports in /info.
const GO_TRACE_AGENT_VERSION: &str = "7.86.1";

/// Go's `serverlessProfileTags`, the span tags profiles also get. `replicate_name` is Go's
/// typo for `replica_name`, so the replica name never reaches profiles.
const PROFILE_TAG_KEYS: [&str; 12] = [
    "subscription_id",
    "resource_group",
    "resource_id",
    "replicate_name",
    "aca.subscription.id",
    "aca.resource.group",
    "aca.resource.id",
    "aca.replica.name",
    "aas.subscription.id",
    "aas.resource.group",
    "aas.resource.id",
    "_dd.origin",
];

fn profile_tags(tags: &std::collections::HashMap<String, String>) -> Vec<(String, String)> {
    PROFILE_TAG_KEYS
        .iter()
        .filter_map(|k| tags.get(*k).map(|v| (k.to_string(), v.clone())))
        .collect()
}

/// Go's `apm_config.span_derived_primary_tags` (honored because serverless-init sets
/// `serverless.enabled`): a JSON list of span tag keys used as extra stats dimensions. A value
/// that is not a JSON list is logged and ignored.
fn span_derived_primary_tags(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Vec::new();
    };
    serde_json::from_str(raw).unwrap_or_else(|e| {
        error!("datadog-init: DD_APM_SPAN_DERIVED_PRIMARY_TAGS is not a JSON list: {e}");
        Vec::new()
    })
}

/// Go's `apm_config.enabled`: true when `DD_APM_ENABLED` is unset or empty, otherwise
/// whether it parses as a Go bool (an unparsable value turns APM off).
pub fn apm_enabled(raw: Option<&str>) -> bool {
    match raw {
        None | Some("") => true,
        v => crate::metrics::parse_bool(v),
    }
}

/// Lets traces received just before exit reach the aggregator. Counted inside
/// `TRACE_STOP_TIMEOUT`, like Go's trace agent draining in-flight traces in Stop.
const AGGREGATOR_SETTLE: Duration = Duration::from_millis(100);

/// Go's per-step shutdown limit for stopping (and flushing) the trace agent
/// (traceStopTimeout, main.go:104). Overrun logs a warning and shutdown goes on.
const TRACE_STOP_TIMEOUT: Duration = Duration::from_millis(2500);

/// How long to wait for the trace agent to listen before starting the app anyway.
const LISTEN_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Agent {
    trace_flusher: Arc<ServerlessTraceFlusher>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Agent {
    /// Starts the trace agent in the background and returns once it accepts connections, so
    /// the app's first span is answered (Go starts the app after its agent components).
    /// `span_modifier` sets the workload's origin and tags on every span.
    pub async fn start(
        workload: &Workload,
        span_modifier: SpanModifier,
        function_tags: std::collections::HashMap<String, String>,
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Agent, Box<dyn std::error::Error>> {
        // libdd-trace-utils has no Container Apps type yet. AzureSpringApp is the
        // closest: no cloud metadata call and no function tags.
        let mut config = Config::new_for_env(workload.app_name(), EnvironmentType::AzureSpringApp)?;
        // Go's tracer payload modifier sends these as `_dd.tags.function`.
        config.tags = Tags::from_map(function_tags);
        config.profiling_extra_tags = Some(profile_tags(&span_modifier.tags));
        config.span_modifier = Some(span_modifier);
        // Go serverless-init 1.13.0's /info: trace-agent version 7.86.1, P0s may be dropped.
        config.info_version = Some(GO_TRACE_AGENT_VERSION.to_string());
        config.client_drop_p0s = Some(true);
        // Go's concentrator, replaced by a no-op when DD_SERVERLESS_INIT_DISABLE_TRACE_STATS is
        // true; tracer stats are forwarded either way.
        config.agent_stats_computation_enabled =
            !crate::metrics::parse_bool(get("DD_SERVERLESS_INIT_DISABLE_TRACE_STATS").as_deref());
        config.forward_client_stats = true;
        config.discard_internal_spans = true;
        config.drop_unsampled = true;
        config.additional_metric_tags =
            span_derived_primary_tags(get("DD_APM_SPAN_DERIVED_PRIMARY_TAGS").as_deref());
        let config = Arc::new(config);

        let (concentrator, concentrator_task) = if config.agent_stats_computation_enabled {
            let (service, handle) = StatsConcentratorService::new(Arc::clone(&config));
            (Some(handle), Some(tokio::spawn(service.run())))
        } else {
            (None, None)
        };

        let trace_flusher = Arc::new(ServerlessTraceFlusher::new(
            Arc::new(Mutex::new(TraceAggregator::default())),
            Arc::clone(&config),
        ));
        let agent = mini_agent::MiniAgent {
            config: Arc::clone(&config),
            env_verifier: Arc::new(env_verifier::ServerlessEnvVerifier::default()),
            trace_processor: Arc::new(trace_processor::ServerlessTraceProcessor::new(
                concentrator.clone(),
                &config,
            )),
            trace_flusher: trace_flusher.clone(),
            stats_processor: Arc::new(stats_processor::ServerlessStatsProcessor {}),
            stats_flusher: Arc::new(stats_flusher::ServerlessStatsFlusher {
                stats_concentrator: concentrator,
            }),
            proxy_flusher: Arc::new(proxy_flusher::ProxyFlusher::new(Arc::clone(&config))),
        };

        // Go's embedded OTel pipeline, when an OTLP receiver endpoint is set (HTTP only here).
        if let Some(endpoint) =
            get("DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_ENDPOINT").filter(|e| !e.is_empty())
        {
            let port = config.dd_apm_receiver_port;
            tokio::spawn(async move {
                if let Err(e) = datadog_trace_agent::otlp::serve(endpoint, port).await {
                    error!("datadog-init: OTLP receiver stopped: {e}");
                }
            });
        }

        let port = config.dd_apm_receiver_port;
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(async move {
            if let Err(e) = agent.start_mini_agent(shutdown_rx, concentrator_task).await {
                error!("datadog-init: trace agent stopped: {e:?}");
            }
        });
        if !wait_for_listener(port, LISTEN_TIMEOUT).await {
            warn!(
                "datadog-init: trace agent not listening on port {port} after {LISTEN_TIMEOUT:?}"
            );
        }
        Ok(Agent {
            trace_flusher,
            shutdown_tx,
            task,
        })
    }

    /// Sends every buffered trace, then stops the agent, which force-flushes the stats
    /// (open buckets too), giving up after Go's trace stop limit.
    pub async fn flush(self) {
        let stop = async {
            tokio::time::sleep(AGGREGATOR_SETTLE).await;
            self.trace_flusher.flush().await;
            let _ = self.shutdown_tx.send(true);
            let _ = self.task.await;
        };
        if !within(TRACE_STOP_TIMEOUT, stop).await {
            warn!(
                "Trace agent did not stop in time, continuing shutdown: context deadline exceeded"
            );
        }
    }
}

/// Runs one shutdown step for at most `limit`. Returns false if the step was cut off.
async fn within(limit: Duration, step: impl std::future::Future<Output = ()>) -> bool {
    tokio::time::timeout(limit, step).await.is_ok()
}

/// Polls until something accepts TCP connections on localhost `port`, or `timeout` passes.
async fn wait_for_listener(port: u16, timeout: Duration) -> bool {
    let poll = async {
        while tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(timeout, poll).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_tags_keep_gos_list() {
        let tags = [
            ("aca.replica.name", "r1"),
            ("replica_name", "r1"),
            ("_dd.origin", "containerapp"),
            ("service", "svc"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        let want = [("aca.replica.name", "r1"), ("_dd.origin", "containerapp")]
            .map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(profile_tags(&tags), want);
    }

    #[test]
    fn span_derived_primary_tags_cases() {
        let cases: [(Option<&str>, &[&str]); 5] = [
            (None, &[]),
            (Some(""), &[]),
            (Some(r#"["parity.region"]"#), &["parity.region"]),
            (Some(r#"["a.b", "c"]"#), &["a.b", "c"]),
            (Some("parity.region"), &[]),
        ];
        for (raw, want) in cases {
            assert_eq!(span_derived_primary_tags(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn internal_span_filter_cases() {
        for c in crate::cases::load("traces.internal-span-filter") {
            let meta = c.input.meta.into_iter().collect();
            let want = c.expected["dropped"].as_bool().unwrap();
            assert_eq!(
                datadog_trace_agent::span_filters::is_internal_span(&meta),
                want,
                "{}",
                c.name
            );
        }
    }

    #[test]
    fn apm_enabled_cases() {
        let cases = [
            (None, true),
            (Some(""), true),
            (Some("true"), true),
            (Some("1"), true),
            (Some("false"), false),
            (Some("0"), false),
            (Some("yes"), false),
        ];
        for (raw, want) in cases {
            assert_eq!(apm_enabled(raw), want, "{raw:?}");
        }
    }

    #[tokio::test]
    async fn within_cuts_off_a_step_that_overruns_its_limit() {
        assert!(within(Duration::from_secs(1), async {}).await);
        let slow = tokio::time::sleep(Duration::from_secs(5));
        assert!(!within(Duration::from_millis(20), slow).await);
    }

    #[tokio::test]
    async fn wait_for_listener_sees_a_bound_port_and_times_out_on_a_free_one() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bound = listener.local_addr().unwrap().port();
        assert!(wait_for_listener(bound, Duration::from_secs(1)).await);
        // Port 1 (tcpmux) has no listener; a just-freed port could be reused by a parallel test.
        assert!(!wait_for_listener(1, Duration::from_millis(50)).await);
    }
}
