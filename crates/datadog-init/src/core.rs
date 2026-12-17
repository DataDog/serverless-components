// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Business logic shared by every workload. Today: the trace agent.

use std::sync::Arc;
use std::time::Duration;

use datadog_trace_agent::{
    aggregator::TraceAggregator,
    config::Config,
    env_verifier, mini_agent, proxy_flusher, stats_flusher, stats_processor,
    trace_flusher::{ServerlessTraceFlusher, TraceFlusher},
    trace_processor,
};
use libdd_trace_utils::trace_utils::EnvironmentType;
use tokio::sync::Mutex;
use tracing::{error, warn};

use crate::workload::Workload;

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
}

impl Agent {
    /// Starts the trace agent in the background and returns once it accepts connections, so
    /// the app's first span is answered (Go starts the app after its agent components).
    pub async fn start(workload: &Workload) -> Result<Agent, Box<dyn std::error::Error>> {
        // libdd-trace-utils has no Container Apps type yet. AzureSpringApp is the
        // closest: no cloud metadata call and no function tags.
        let config = Arc::new(Config::new_for_env(
            workload.app_name(),
            EnvironmentType::AzureSpringApp,
        )?);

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

        let port = config.dd_apm_receiver_port;
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let _keep_open = shutdown_tx;
            if let Err(e) = agent.start_mini_agent(shutdown_rx, None).await {
                error!("datadog-init: trace agent stopped: {e:?}");
            }
        });
        if !wait_for_listener(port, LISTEN_TIMEOUT).await {
            warn!(
                "datadog-init: trace agent not listening on port {port} after {LISTEN_TIMEOUT:?}"
            );
        }
        Ok(Agent { trace_flusher })
    }

    /// Sends every buffered trace, giving up after Go's trace stop limit.
    pub async fn flush(&self) {
        let stop = async {
            tokio::time::sleep(AGGREGATOR_SETTLE).await;
            self.trace_flusher.flush().await;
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
        drop(listener);
        assert!(!wait_for_listener(bound, Duration::from_millis(50)).await);
    }
}
