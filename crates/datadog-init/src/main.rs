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
mod env;
mod gcp;
mod health;
mod job;
mod json_aggregator;
mod lifecycle;
mod logs;
mod logs_intake;
mod metadata;
mod metrics;
mod multiline;
mod otlp;
mod otlp_metrics;
mod proxy;
mod rules;
mod settings;
mod stack_trace;
mod tags;
mod tailer;
mod workload;

use tracing::{error, info, warn};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = lifecycle::Mode::from_args(&args);
    // Before the runtime starts any thread, so setting our own env is sound.
    let sidecar = mode == lifecycle::Mode::Sidecar;
    env::record_start();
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
    // Go exits when its logger can't be set up, before it prints anything.
    if !agent_log::init(env("DD_LOG_LEVEL").as_deref(), mode.logger_name()) {
        return 1;
    }

    let mut workload = workload::Workload::detect(env);
    if let Some(msg) = workload.unsupported_arch_message(std::env::consts::ARCH) {
        error!("{msg}");
    }
    // Go exits with log.Fatalf, whose message never reaches the output.
    if workload.init_fails(env) {
        return 1;
    }

    workload.resolve_gcp(gcp::BASE_URL).await;

    let api_key = settings::api_key(env("DD_API_KEY").as_deref());
    let has_key = api_key.is_some();
    if let Some(port) = health::port(env("DD_HEALTH_PORT").as_deref()) {
        health::start(port, has_key).await;
    }

    // Go runs as a sidecar when it gets no arguments.
    let mut span_modifier = datadog_trace_agent::trace_processor::SpanModifier {
        origin: tags::origin(&workload).to_string(),
        tags: tags::trace_agent_tags(tags::trace_tags(&workload, args.is_empty(), env), env),
        job: None,
    };
    // Go's Cloud Run jobs task span, when APM and DD_TRACE_ENABLED are on (and a key is set).
    let job = (matches!(workload, workload::Workload::CloudRunJob { .. })
        && api_key.is_some()
        && core::apm_enabled(env("DD_APM_ENABLED").as_deref())
        && job::trace_enabled(env("DD_TRACE_ENABLED").as_deref()))
    .then(|| job::Job::new(&span_modifier.tags));
    span_modifier.job = job.as_ref().map(job::Job::modifier);
    // Without a key Go runs the app with no trace agent and DogStatsD off. Logs still pass through.
    let (agent, metadata) = if let Some(api_key) = api_key.as_deref() {
        let agent = if core::apm_enabled(env("DD_APM_ENABLED").as_deref()) {
            match core::Agent::start(&workload, span_modifier, tags::function_tags(env), env).await
            {
                Ok(a) => Some(a),
                Err(e) => {
                    error!("datadog-init: trace agent not started: {e}");
                    None
                }
            }
        } else {
            info!("Trace agent is disabled");
            None
        };
        let tags = tags::trace_tags(&workload, args.is_empty(), env);
        let metadata = metadata::start(api_key, &workload, &tags, &args, env);
        (agent, metadata)
    } else {
        warn!(
            "DD_API_KEY is not set; trace and metric collection are disabled. Set DD_API_KEY to enable monitoring."
        );
        (None, None)
    };
    // Go runs its aggregator and forwarder even without a key.
    let metric_tags = tags::MetricTags::new(&workload, args.is_empty(), env);
    let metrics = metrics::Metrics::start(
        api_key.as_deref(),
        workload.metric_names(),
        &metric_tags,
        env,
    )
    .await
    .inspect_err(|e| error!("datadog-init: DogStatsD not started: {e}"))
    .ok();

    // Go starts the logs agent even without an API key.
    let mut logs = logs::Logs::start(
        &workload,
        args.is_empty(),
        api_key.as_deref().unwrap_or_default(),
        env,
    )
    .inspect_err(|e| error!("datadog-init: logs agent not started: {e}"))
    .ok();
    // Only the in-process app has pipes to capture; the sidecar tails files.
    let capture = logs.as_mut().and_then(logs::Logs::take_capture);

    // Both modes end with the same shutdown flush.
    let (code, run_error) = match mode {
        lifecycle::Mode::Sidecar => {
            // Nothing writes to the capture here: drop it so the logs exit flush doesn't
            // wait 1.5 s for it to close.
            drop(capture);
            (lifecycle::run_sidecar().await, None)
        }
        lifecycle::Mode::InProcess => {
            lifecycle::run_in_process_with_error(&args, lifecycle::listen_for_signals(), capture)
                .await
        }
    };
    // Go's shutdown order, each step with Go's limit: the shutdown metrics and the collector
    // stop, the job span, the trace agent (2.5 s), the logs flush (1.5 s), the metadata stop
    // hook (250 ms), then the metrics aggregator (2 s) and forwarder (3 s).
    if let Some(metrics) = &metrics {
        metrics.shutdown_metrics(code);
    }
    if let (Some(job), Some(agent)) = (&job, &agent) {
        job.submit(agent.port, run_error.as_deref().map(|e| (e, code)))
            .await;
    }
    if let Some(agent) = agent {
        agent.flush().await;
    }
    if let Some(logs) = logs {
        logs.shutdown().await;
    }
    if let Some(metadata) = metadata {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(250), metadata).await;
    }
    if let Some(metrics) = metrics {
        metrics.flush().await;
    }
    code
}
