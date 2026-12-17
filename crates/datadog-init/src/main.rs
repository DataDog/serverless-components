// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]

mod core;
mod lifecycle;
mod metrics;
mod workload;

use tracing::{error, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_env("DD_LOG_LEVEL").unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let workload = workload::Workload::detect(|k| std::env::var(k).ok());

    let api_key = std::env::var("DD_API_KEY").unwrap_or_default();
    let api_key = api_key.trim();
    let (agent, metrics) = if api_key.is_empty() {
        warn!(
            "DD_API_KEY is not set; trace and metric collection are disabled. Set DD_API_KEY to enable monitoring."
        );
        (None, None)
    } else {
        let agent = core::Agent::start(&workload)
            .inspect_err(|e| error!("datadog-init: trace agent not started: {e}"))
            .ok();
        let metrics = metrics::Metrics::start(api_key, |k| std::env::var(k).ok())
            .await
            .inspect_err(|e| error!("datadog-init: DogStatsD not started: {e}"))
            .ok();
        (agent, metrics)
    };

    let signals = lifecycle::listen_for_signals();
    let code = lifecycle::run_in_process(&args, signals).await;
    if let Some(agent) = agent {
        agent.flush().await;
    }
    if let Some(metrics) = metrics {
        metrics.flush().await;
    }
    std::process::exit(code);
}
