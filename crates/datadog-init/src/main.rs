// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]

#[cfg(test)]
mod cases;
mod core;
mod enhanced;
mod lifecycle;
mod metadata;
mod metrics;
mod tags;
mod workload;

use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_env("DD_LOG_LEVEL").unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let env = |k: &str| std::env::var(k).ok();
    let workload = workload::Workload::detect(env);
    if let Some(msg) = workload.unsupported_arch_message(std::env::consts::ARCH) {
        error!("{msg}");
    }
    // Go exits with log.Fatalf, whose message never reaches the output.
    if workload.init_fails(env) {
        std::process::exit(1);
    }

    // Go runs as a sidecar when it gets no arguments.
    let span_modifier = datadog_trace_agent::trace_processor::SpanModifier {
        origin: tags::origin(&workload).to_string(),
        tags: tags::trace_agent_tags(tags::trace_tags(&workload, args.is_empty(), env), env),
    };
    let api_key = std::env::var("DD_API_KEY").unwrap_or_default();
    let api_key = api_key.trim();
    let (agent, metrics, metadata) = if api_key.is_empty() {
        warn!(
            "DD_API_KEY is not set; trace and metric collection are disabled. Set DD_API_KEY to enable monitoring."
        );
        (None, None, None)
    } else {
        let agent = if core::apm_enabled(env("DD_APM_ENABLED").as_deref()) {
            core::Agent::start(&workload, span_modifier, tags::function_tags(env), env)
                .inspect_err(|e| error!("datadog-init: trace agent not started: {e}"))
                .ok()
        } else {
            info!("Trace agent is disabled");
            None
        };
        let metric_tags = tags::MetricTags::new(&workload, args.is_empty(), env);
        let metrics = metrics::Metrics::start(api_key, workload.metric_names(), &metric_tags, env)
            .await
            .inspect_err(|e| error!("datadog-init: DogStatsD not started: {e}"))
            .ok();
        let tags = tags::trace_tags(&workload, args.is_empty(), env);
        let metadata = metadata::start(api_key, &workload, &tags, &args, env);
        (agent, metrics, metadata)
    };

    let signals = lifecycle::listen_for_signals();
    let code = lifecycle::run_in_process(&args, signals).await;
    if let Some(agent) = agent {
        agent.flush().await;
    }
    if let Some(metrics) = metrics {
        metrics.shutdown().await;
    }
    // Go's metadata stop hook gets a 250 ms grace.
    if let Some(metadata) = metadata {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(250), metadata).await;
    }
    std::process::exit(code);
}
