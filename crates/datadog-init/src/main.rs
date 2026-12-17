// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]

mod core;
mod env;
mod health;
mod lifecycle;
mod settings;
mod workload;

use tracing::{error, warn};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = lifecycle::Mode::from_args(&args);
    // Before the runtime starts any thread, so setting our own env is sound.
    let sidecar = mode == lifecycle::Mode::Sidecar;
    for (k, v) in env::defaults(sidecar, |k| std::env::var_os(k).map(|_| String::new())) {
        // SAFETY: still single-threaded here.
        unsafe { std::env::set_var(k, v) };
    }
    let code = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt.block_on(run(mode, args)),
        Err(e) => {
            eprintln!("datadog-init: no tokio runtime: {e}");
            1
        }
    };
    std::process::exit(code);
}

async fn run(mode: lifecycle::Mode, args: Vec<String>) -> i32 {
    let env = |k: &str| std::env::var(k).ok();
    tracing_subscriber::fmt()
        .with_max_level(settings::log_level(env("DD_LOG_LEVEL").as_deref()))
        .event_format(settings::GoFormat(mode.logger_name()))
        .init();

    let workload = workload::Workload::detect(env);

    let has_key = settings::api_key(env("DD_API_KEY").as_deref()).is_some();
    if let Some(port) = health::port(env("DD_HEALTH_PORT").as_deref()) {
        health::start(port, has_key).await;
    }

    // Without a key Go runs the app with no trace agent and DogStatsD off (the metrics agent,
    // once added, must not start either). Logs still pass through.
    let agent = if !has_key {
        warn!(
            "DD_API_KEY is not set; trace and metric collection are disabled. Set DD_API_KEY to enable monitoring."
        );
        None
    } else {
        match core::Agent::start(&workload).await {
            Ok(a) => Some(a),
            Err(e) => {
                error!("datadog-init: trace agent not started: {e}");
                None
            }
        }
    };

    // Both modes end with the same shutdown flush.
    let code = match mode {
        lifecycle::Mode::Sidecar => lifecycle::run_sidecar().await,
        lifecycle::Mode::InProcess => {
            lifecycle::run_in_process(&args, lifecycle::listen_for_signals()).await
        }
    };
    if let Some(agent) = agent {
        agent.flush().await;
    }
    code
}
