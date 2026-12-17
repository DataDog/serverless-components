// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]

mod agent_log;
#[cfg(test)]
mod cases;
mod cgroup;
mod core;
mod enhanced;
mod lifecycle;
mod logs;
mod metrics;
mod multiline;
mod otlp;
mod rules;
mod tags;
mod tailer;
mod workload;

use tracing::{error, warn};

#[tokio::main]
async fn main() {
    // Go exits when its logger can't be set up, before it prints anything.
    if !agent_log::init(std::env::var("DD_LOG_LEVEL").ok().as_deref()) {
        std::process::exit(1);
    }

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
        tags: tags::trace_tags(&workload, args.is_empty(), env),
    };
    let api_key = std::env::var("DD_API_KEY").unwrap_or_default();
    let api_key = api_key.trim();
    let (agent, metrics) = if api_key.is_empty() {
        warn!(
            "DD_API_KEY is not set; trace and metric collection are disabled. Set DD_API_KEY to enable monitoring."
        );
        (None, None)
    } else {
        let agent = core::Agent::start(&workload, span_modifier)
            .inspect_err(|e| error!("datadog-init: trace agent not started: {e}"))
            .ok();
        let metric_tags = tags::MetricTags::new(&workload, args.is_empty(), env);
        let metrics = metrics::Metrics::start(api_key, workload.metric_names(), &metric_tags, env)
            .await
            .inspect_err(|e| error!("datadog-init: DogStatsD not started: {e}"))
            .ok();
        (agent, metrics)
    };

    // Go starts the logs agent even without an API key.
    let mut logs = logs::Logs::start(&workload, args.is_empty(), api_key, env)
        .inspect_err(|e| error!("datadog-init: logs agent not started: {e}"))
        .ok();
    let capture = logs.as_mut().and_then(logs::Logs::take_capture);

    let signals = lifecycle::listen_for_signals();
    let code = lifecycle::run_in_process(&args, signals, capture).await;
    if let Some(agent) = agent {
        agent.flush().await;
    }
    if let Some(metrics) = metrics {
        metrics.shutdown().await;
    }
    if let Some(logs) = logs {
        logs.shutdown().await;
    }
    std::process::exit(code);
}
