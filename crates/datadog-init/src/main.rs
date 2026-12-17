// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]

#[cfg(test)]
mod cases;
mod core;
mod lifecycle;
mod tags;
mod workload;

use tracing::error;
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
        tags: tags::trace_tags(&workload, args.is_empty(), env),
    };
    let agent = match core::Agent::start(&workload, span_modifier) {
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
