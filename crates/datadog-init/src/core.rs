// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Business logic shared by every workload. Today: the trace agent.

use std::sync::Arc;
use std::time::Duration;

use datadog_trace_agent::{
    aggregator::TraceAggregator,
    config::{Config, Tags},
    env_verifier, mini_agent, proxy_flusher, stats_flusher, stats_processor,
    trace_flusher::{ServerlessTraceFlusher, TraceFlusher},
    trace_processor::{self, SpanModifier},
};
use libdd_trace_utils::trace_utils::EnvironmentType;
use tokio::sync::Mutex;
use tracing::error;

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

/// Lets traces received just before exit reach the aggregator.
const AGGREGATOR_SETTLE: Duration = Duration::from_millis(100);

pub struct Agent {
    trace_flusher: Arc<ServerlessTraceFlusher>,
}

impl Agent {
    /// Starts the trace agent in the background.
    /// `span_modifier` sets the workload's origin and tags on every span.
    pub fn start(
        workload: &Workload,
        span_modifier: SpanModifier,
        function_tags: std::collections::HashMap<String, String>,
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
        let config = Arc::new(config);

        let trace_flusher = Arc::new(ServerlessTraceFlusher::new(
            Arc::new(Mutex::new(TraceAggregator::default())),
            Arc::clone(&config),
        ));
        let agent = mini_agent::MiniAgent {
            config: Arc::clone(&config),
            env_verifier: Arc::new(env_verifier::ServerlessEnvVerifier::default()),
            trace_processor: Arc::new(trace_processor::ServerlessTraceProcessor::new(
                None, &config,
            )),
            trace_flusher: trace_flusher.clone(),
            stats_processor: Arc::new(stats_processor::ServerlessStatsProcessor {}),
            stats_flusher: Arc::new(stats_flusher::ServerlessStatsFlusher {
                stats_concentrator: None,
            }),
            proxy_flusher: Arc::new(proxy_flusher::ProxyFlusher::new(Arc::clone(&config))),
        };

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let _keep_open = shutdown_tx;
            if let Err(e) = agent.start_mini_agent(shutdown_rx, None).await {
                error!("datadog-init: trace agent stopped: {e:?}");
            }
        });
        Ok(Agent { trace_flusher })
    }

    /// Sends every buffered trace.
    pub async fn flush(&self) {
        tokio::time::sleep(AGGREGATOR_SETTLE).await;
        self.trace_flusher.flush().await;
    }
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
}
