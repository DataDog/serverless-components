// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]

mod core;
mod lifecycle;
mod workload;

use tracing::error;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_env("DD_LOG_LEVEL").unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let workload = workload::Workload::detect(|k| std::env::var(k).ok());

    let agent = match core::Agent::start(&workload).await {
        Ok(a) => Some(a),
        Err(e) => {
            error!("datadog-init: trace agent not started: {e}");
            None
        }
    };

    let signals = lifecycle::listen_for_signals();
    let code = lifecycle::run_in_process(&args, signals).await;
    if let Some(agent) = agent {
        agent.flush().await;
    }
    std::process::exit(code);
}
