// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), deny(clippy::panic))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![cfg_attr(not(test), deny(clippy::todo))]
#![cfg_attr(not(test), deny(clippy::unimplemented))]

use std::{env, sync::Arc};
use tokio::{
    sync::Mutex as TokioMutex,
    time::{Duration, interval},
};
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;
use zstd::zstd_safe::CompressionLevel;

use datadog_trace_agent::{
    aggregator::TraceAggregator,
    config, env_verifier, mini_agent, proxy_flusher, stats_concentrator_service, stats_flusher,
    stats_processor,
    trace_flusher::{self, TraceFlusher},
    trace_processor,
};

use datadog_metrics_collector::azure_cpu::CpuMetricsCollector;

use libdd_common::azure_app_services;
use libdd_trace_utils::{config_utils::read_cloud_env, trace_utils::EnvironmentType};

use metadata::run_metadata_reporter;

use datadog_fips::reqwest_adapter::create_reqwest_client_builder;
use datadog_logs_agent::{
    AggregatorHandle as LogAggregatorHandle, AggregatorService as LogAggregatorService,
    Destination as LogDestination, LogFlusher, LogFlusherConfig, LogServer, LogServerConfig,
    otlp_receiver::{BaseFields, OtlpLogsServer},
};
use dogstatsd::{
    aggregator::{AggregatorHandle, AggregatorService},
    api_key::ApiKeyFactory,
    constants::CONTEXTS,
    datadog::{MetricsIntakeUrlPrefix, RetryStrategy, Site},
    dogstatsd::{DogStatsD, DogStatsDConfig},
    flusher::{Flusher, FlusherConfig},
    util::parse_metric_namespace,
};

use datadog_metrics_collector::azure_instance::InstanceMetricsCollector;
use dogstatsd::metric::{EMPTY_TAGS, SortedTags};
use tokio_util::sync::CancellationToken;

const CPU_METRICS_COLLECTION_INTERVAL_SECS: u64 = 1;
const DOGSTATSD_FLUSH_INTERVAL: u64 = 10;
const INSTANCE_METRICS_COLLECTION_INTERVAL_SECS: u64 = 3;
const DOGSTATSD_TIMEOUT_DURATION: Duration = Duration::from_secs(5);
const DEFAULT_DOGSTATSD_PORT: u16 = 8125;
const DEFAULT_LOG_INTAKE_PORT: u16 = 10517;
const AGENT_HOST: &str = "0.0.0.0";

struct StatsConcentratorComponents {
    handle: stats_concentrator_service::StatsConcentratorHandle,
    service_handle: tokio::task::JoinHandle<()>,
}

#[tokio::main]
pub async fn main() {
    let log_level = env::var("DD_LOG_LEVEL")
        .map(|val| val.to_lowercase())
        .unwrap_or("info".to_string());

    let (_, env_type) = match read_cloud_env() {
        Some(value) => value,
        None => {
            error!("Unable to identify environment. Shutting down Mini Agent.");
            return;
        }
    };

    let dogstatsd_tags = match env_type {
        EnvironmentType::CloudFunction => "origin:cloudfunction,dd.origin:cloudfunction",
        EnvironmentType::AzureFunction => "origin:azurefunction,dd.origin:azurefunction",
        EnvironmentType::AzureSpringApp => "origin:azurespringapp,dd.origin:azurespringapp",
        EnvironmentType::LambdaFunction => "origin:lambda,dd.origin:lambda", // historical reasons
    };

    let dd_api_key: Option<String> = env::var("DD_API_KEY").ok();

    // Windows named pipe name for DogStatsD.
    // Normalize by adding \\.\pipe\ prefix if not present
    let dd_dogstatsd_windows_pipe_name: Option<String> = {
        #[cfg(all(windows, feature = "windows-pipes"))]
        {
            env::var("DD_DOGSTATSD_WINDOWS_PIPE_NAME")
                .ok()
                .map(|pipe_name| {
                    if pipe_name.starts_with("\\\\.\\pipe\\") || pipe_name.starts_with(r"\\.\pipe\")
                    {
                        pipe_name
                    } else {
                        format!(r"\\.\pipe\{}", pipe_name)
                    }
                })
        }
        #[cfg(not(all(windows, feature = "windows-pipes")))]
        {
            None
        }
    };
    let dd_dogstatsd_port_setting = env::var("DD_DOGSTATSD_PORT").ok();
    let dd_dogstatsd_port = decide_dogstatsd_port(
        dd_dogstatsd_windows_pipe_name.is_some(),
        dd_dogstatsd_port_setting.as_deref(),
    );
    let dd_site = env::var("DD_SITE").unwrap_or_else(|_| "datadoghq.com".to_string());
    let dd_use_dogstatsd = env::var("DD_USE_DOGSTATSD")
        .map(|val| val.to_lowercase() != "false")
        .unwrap_or(true);
    let dd_statsd_metric_namespace: Option<String> = env::var("DD_STATSD_METRIC_NAMESPACE")
        .ok()
        .and_then(|val| parse_metric_namespace(&val));

    let dd_enhanced_metrics = env_type == EnvironmentType::AzureFunction
        && env::var("DD_ENHANCED_METRICS_ENABLED")
            .map(|val| val.to_lowercase() != "false")
            .unwrap_or(true);

    let https_proxy = env::var("DD_PROXY_HTTPS")
        .or_else(|_| env::var("HTTPS_PROXY"))
        .ok();
    let dd_logs_enabled = env::var("DD_LOGS_ENABLED")
        .map(|val| val.to_lowercase() == "true")
        .unwrap_or(false);
    let dd_logs_port: u16 = env::var("DD_LOGS_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(DEFAULT_LOG_INTAKE_PORT);

    let instance_metric_enabled = env_type == EnvironmentType::AzureFunction;

    debug!("Starting serverless trace mini agent");

    let env_filter = format!("h2=off,hyper=off,rustls=off,{}", log_level);

    #[allow(clippy::expect_used)]
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_env_filter(
            EnvFilter::try_new(env_filter).expect("could not parse log level in configuration"),
        )
        .with_level(true)
        .with_thread_names(false)
        .with_thread_ids(false)
        .with_line_number(false)
        .with_file(false)
        .with_target(true)
        .without_time()
        .finish();

    #[allow(clippy::expect_used)]
    tracing::subscriber::set_global_default(subscriber).expect("setting default subscriber failed");

    debug!("Logging subsystem enabled");

    // Logged here, after the subscriber is installed, so the warning isn't dropped.
    if let Some(ref port) = dd_dogstatsd_port_setting
        && port.parse::<u16>().is_err()
    {
        warn!("DD_DOGSTATSD_PORT={port:?} is not a valid port, so it is ignored");
    }

    // Metadata runs independently from traces and metrics so failures cannot
    // block mini-agent startup or request handling.
    let metadata_api_key = dd_api_key.clone();
    let metadata_site = dd_site.clone();
    let metadata_proxy = https_proxy.clone();
    let metadata_env = env_type.clone();
    tokio::spawn(async move {
        run_metadata_reporter(
            metadata_api_key.as_deref(),
            &metadata_site,
            metadata_proxy.as_deref(),
            metadata_env,
        )
        .await;
    });

    let env_verifier = Arc::new(env_verifier::ServerlessEnvVerifier::default());

    let config = match config::Config::new() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            error!("Error creating config on serverless trace mini agent startup: {e}");
            return;
        }
    };

    let stats_concentrator = if config.agent_stats_computation_enabled {
        info!("agent stats computation enabled");
        let (service, handle) =
            stats_concentrator_service::StatsConcentratorService::new(config.clone());
        Some(StatsConcentratorComponents {
            service_handle: tokio::spawn(service.run()),
            handle,
        })
    } else {
        info!("agent stats computation disabled");
        None
    };

    let trace_processor = Arc::new(trace_processor::ServerlessTraceProcessor::new(
        stats_concentrator.as_ref().map(|c| c.handle.clone()),
        &config,
    ));

    let stats_flusher = Arc::new(stats_flusher::ServerlessStatsFlusher {
        stats_concentrator: stats_concentrator.as_ref().map(|c| c.handle.clone()),
    });
    let stats_processor = Arc::new(stats_processor::ServerlessStatsProcessor {});

    let trace_aggregator = Arc::new(TokioMutex::new(TraceAggregator::default()));
    let trace_flusher = Arc::new(trace_flusher::ServerlessTraceFlusher::new(
        trace_aggregator,
        Arc::clone(&config),
    ));

    let proxy_flusher = Arc::new(proxy_flusher::ProxyFlusher::new(Arc::clone(&config)));

    let mini_agent = Box::new(mini_agent::MiniAgent {
        config: Arc::clone(&config),
        env_verifier,
        trace_processor,
        trace_flusher,
        stats_processor,
        stats_flusher,
        proxy_flusher,
    });

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let res = mini_agent
            .start_mini_agent(shutdown_rx, stats_concentrator.map(|c| c.service_handle))
            .await;
        if let Err(e) = res {
            error!("Error when starting serverless trace mini agent: {e:?}");
        }
    });

    let enabled_metrics_components = decide_metrics_components(
        dd_use_dogstatsd,
        instance_metric_enabled,
        dd_enhanced_metrics,
    );

    // The metrics aggregator and flusher are started together and shared between dogstatsd and enhanced metrics,
    // so they are started if either is enabled.
    let (metrics_flusher, aggregator_handle) =
        if enabled_metrics_components.start_metrics_aggregator_and_flusher {
            debug!("Creating metrics flusher and aggregator");

            let (flusher, handle) = start_aggregator(
                dd_api_key.clone(),
                dd_site,
                https_proxy.clone(),
                dogstatsd_tags,
            )
            .await;

            if enabled_metrics_components.start_dogstatsd_listener {
                debug!("Starting dogstatsd");
                let _ = start_dogstatsd_listener(
                    dd_dogstatsd_port,
                    handle.clone(),
                    dd_statsd_metric_namespace,
                    #[cfg(all(windows, feature = "windows-pipes"))]
                    dd_dogstatsd_windows_pipe_name.clone(),
                )
                .await;
                // With a named pipe, the dogstatsd crate logs the pipe and the UDP result.
                if dd_dogstatsd_windows_pipe_name.is_none() {
                    info!("dogstatsd-udp: starting to listen on port {dd_dogstatsd_port}");
                }
            } else {
                info!("dogstatsd disabled");
            }
            (flusher, Some(handle))
        } else {
            info!("dogstatsd and enhanced metrics disabled");
            (None, None)
        };

    // Skip enhanced metrics collection if we can't flush metrics
    let instance_collector: Option<InstanceMetricsCollector> =
        if enabled_metrics_components.start_instance_metrics_collector && metrics_flusher.is_some()
        {
            aggregator_handle.as_ref().and_then(|handle| {
                let tags = datadog_metrics_collector::azure_tags::build_enhanced_metrics_tags();
                InstanceMetricsCollector::new(handle.clone(), tags)
            })
        } else {
            None
        };

    let mut cpu_collector =
        if enabled_metrics_components.start_cpu_metrics_collector && metrics_flusher.is_some() {
            aggregator_handle.as_ref().map(|handle| {
                let tags = datadog_metrics_collector::azure_tags::build_enhanced_metrics_tags();
                CpuMetricsCollector::new(handle.clone(), tags)
            })
        } else {
            if !enabled_metrics_components.start_cpu_metrics_collector {
                info!("Enhanced metrics disabled");
            } else {
                info!("Enhanced metrics enabled but metrics flusher not found");
            }
            None
        };

    let (log_flusher, _log_aggregator_handle): (Option<LogFlusher>, Option<LogAggregatorHandle>) =
        if dd_logs_enabled {
            debug!("Starting log agent");
            let receiver = decide_logs_listener(
                &env_type,
                env::var("OTEL_EXPORTER_OTLP_ENDPOINT").ok().as_deref(),
                dd_logs_port,
                azure_log_base_fields_from_env,
            );
            match receiver.and_then(|receiver| start_log_agent(dd_api_key, https_proxy, receiver)) {
                Some((flusher, handle)) => {
                    info!("log agent started");
                    (Some(flusher), Some(handle))
                }
                None => {
                    warn!("log agent failed to start, log flushing disabled");
                    (None, None)
                }
            }
        } else {
            info!("log agent disabled");
            (None, None)
        };

    let mut flush_interval = interval(Duration::from_secs(DOGSTATSD_FLUSH_INTERVAL));
    let mut instance_metrics_collection_interval = interval(Duration::from_secs(
        INSTANCE_METRICS_COLLECTION_INTERVAL_SECS,
    ));
    let mut cpu_collection_interval =
        interval(Duration::from_secs(CPU_METRICS_COLLECTION_INTERVAL_SECS));
    flush_interval.tick().await; // discard first tick, which is instantaneous
    instance_metrics_collection_interval.tick().await;
    cpu_collection_interval.tick().await;

    // Builders for log batches that failed transiently in the previous flush
    // cycle. They are redriven on the next cycle before new batches are sent.
    let mut pending_log_retries: Vec<reqwest::RequestBuilder> = Vec::new();

    loop {
        tokio::select! {
            _ = flush_interval.tick() => {
                if let Some(metrics_flusher) = metrics_flusher.clone() {
                    debug!("Flushing dogstatsd metrics");
                    tokio::spawn(async move {
                        metrics_flusher.flush().await;
                    });
                }

                if let Some(log_flusher) = log_flusher.as_ref() {
                    let retry_in = std::mem::take(&mut pending_log_retries);
                    let failed = log_flusher.flush(retry_in).await;
                    if !failed.is_empty() {
                        // TODO: surface flush failures into health/metrics telemetry so
                        // operators have a durable signal beyond log lines when logs are
                        // being dropped (e.g. increment a statsd counter or set a gauge).
                        warn!(
                            "log agent flush failed for {} batch(es); will retry next cycle",
                            failed.len()
                        );
                        pending_log_retries = failed;
                    }
                }
            }
            _ = instance_metrics_collection_interval.tick(), if instance_collector.is_some() => {
                if let Some(ref collector) = instance_collector {
                    collector.collect_and_submit();
                }
            }
            _ = cpu_collection_interval.tick(), if cpu_collector.is_some() => {
                if let Some(ref mut collector) = cpu_collector {
                    collector.collect_and_submit();
                }
            }
        }
    }
}

/// Starts the metrics aggregator service and creates a flusher to send
/// aggregated metrics to the Datadog intake.
async fn start_aggregator(
    dd_api_key: Option<String>,
    dd_site: String,
    https_proxy: Option<String>,
    dogstatsd_tags: &str,
) -> (Option<Flusher>, AggregatorHandle) {
    // Create the aggregator service
    #[allow(clippy::expect_used)]
    let (service, handle) = AggregatorService::new(
        SortedTags::parse(dogstatsd_tags).unwrap_or(EMPTY_TAGS),
        CONTEXTS,
    )
    .expect("Failed to create aggregator service");

    // Start the aggregator service in the background
    tokio::spawn(service.run());

    let metrics_flusher = match dd_api_key {
        Some(dd_api_key) => {
            let client = match build_metrics_client(https_proxy, DOGSTATSD_TIMEOUT_DURATION) {
                Ok(client) => client,
                Err(e) => {
                    error!("Failed to build HTTP client: {e}, won't flush metrics");
                    return (None, handle);
                }
            };
            let metrics_intake_url_prefix = match Site::new(dd_site)
                .map_err(|e| e.to_string())
                .and_then(|site| {
                    MetricsIntakeUrlPrefix::new(Some(site), None).map_err(|e| e.to_string())
                }) {
                Ok(prefix) => prefix,
                Err(e) => {
                    error!("Failed to create metrics intake URL: {e}, won't flush metrics");
                    return (None, handle);
                }
            };

            let metrics_flusher = Flusher::new(FlusherConfig {
                api_key_factory: Arc::new(ApiKeyFactory::new(&dd_api_key)),
                aggregator_handle: handle.clone(),
                metrics_intake_url_prefix,
                client,
                retry_strategy: RetryStrategy::LinearBackoff(3, 1),
                compression_level: CompressionLevel::try_from(6).unwrap_or_default(),
            });
            Some(metrics_flusher)
        }
        None => {
            error!("DD_API_KEY not set, won't flush metrics");
            None
        }
    };

    (metrics_flusher, handle)
}

async fn start_dogstatsd_listener(
    port: u16,
    handle: AggregatorHandle,
    metric_namespace: Option<String>,
    #[cfg(all(windows, feature = "windows-pipes"))] windows_pipe_name: Option<String>,
) -> CancellationToken {
    #[cfg(all(windows, feature = "windows-pipes"))]
    let dogstatsd_config = DogStatsDConfig {
        host: AGENT_HOST.to_string(),
        port,
        metric_namespace,
        windows_pipe_name,
        so_rcvbuf: None,
        buffer_size: None,
        queue_size: None,
    };

    #[cfg(not(all(windows, feature = "windows-pipes")))]
    let dogstatsd_config = DogStatsDConfig {
        host: AGENT_HOST.to_string(),
        port,
        metric_namespace,
        so_rcvbuf: None,
        buffer_size: None,
        queue_size: None,
    };
    let dogstatsd_cancel_token = tokio_util::sync::CancellationToken::new();

    // Use handle in DogStatsD (cheap to clone)
    let dogstatsd_client = DogStatsD::new(
        &dogstatsd_config,
        handle.clone(),
        dogstatsd_cancel_token.clone(),
    )
    .await;

    let spin_cancel_token = dogstatsd_cancel_token.clone();
    tokio::spawn(async move {
        dogstatsd_client.spin().await;
        if !spin_cancel_token.is_cancelled() {
            error!("dogstatsd: listener stopped unexpectedly.");
        }
    });

    dogstatsd_cancel_token
}

fn build_metrics_client(
    https_proxy: Option<String>,
    timeout: Duration,
) -> Result<reqwest::Client, Box<dyn std::error::Error>> {
    let mut builder = create_reqwest_client_builder()?.timeout(timeout);
    if let Some(proxy) = https_proxy {
        builder = builder.proxy(reqwest::Proxy::https(proxy)?);
    }
    Ok(builder.build()?)
}

/// The server that feeds the log agent: the HTTP intake, or on Azure Functions the OTLP/gRPC server that receives the Functions host's logs.
enum LogsListener {
    Http { port: u16 },
    Otlp { port: u16, base: BaseFields },
}

fn start_log_agent(
    dd_api_key: Option<String>,
    https_proxy: Option<String>,
    receiver: LogsListener,
) -> Option<(LogFlusher, LogAggregatorHandle)> {
    let Some(api_key) = dd_api_key else {
        error!("DD_API_KEY not set, log agent disabled");
        return None;
    };

    let (service, handle): (LogAggregatorService, LogAggregatorHandle) =
        LogAggregatorService::new();
    tokio::spawn(service.run());

    let client = create_reqwest_client_builder()
        .map_err(|e| error!("failed to create FIPS HTTP client for log agent: {e}"))
        .ok()
        .and_then(|b| {
            let mut builder = b.timeout(DOGSTATSD_TIMEOUT_DURATION);
            if let Some(ref proxy) = https_proxy {
                match reqwest::Proxy::https(proxy.as_str()) {
                    Ok(p) => builder = builder.proxy(p),
                    Err(e) => error!("invalid HTTPS proxy for log agent: {e}"),
                }
            }
            match builder.build() {
                Ok(c) => Some(c),
                Err(e) => {
                    error!("failed to build HTTP client for log agent: {e}");
                    None
                }
            }
        });

    let client = client?; // error already logged above

    let config = LogFlusherConfig {
        api_key,
        ..LogFlusherConfig::from_env()
    };

    // Fail fast: OPW mode with an empty URL will always produce a network error at flush time.
    if let LogDestination::ObservabilityPipelinesWorker { url } = &config.mode
        && url.is_empty()
    {
        error!(
            "OPW mode enabled but DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_URL is empty — log agent disabled"
        );
        return None;
    }

    match receiver {
        LogsListener::Http { port } => {
            let server = LogServer::new(
                LogServerConfig {
                    host: AGENT_HOST.to_string(),
                    port,
                },
                handle.clone(),
            );
            // TODO(SVLS-bind-fail-fast): `LogServer::serve` binds the port inside the
            // spawned task, so any bind failure (e.g. port already in use) is only
            // logged as an error and silently swallowed — this function still returns
            // `Some(...)` and the caller logs "log agent started" even though the
            // server never came up.
            // Fix: split `LogServer` into a `bind() -> Result<BoundLogServer, io::Error>`
            // step and a `BoundLogServer::serve()` accept-loop step (both in server.rs).
            // Make this fn `async`, call `server.bind().await`, return `None` on error,
            // and only spawn `bound.serve()` after a successful bind. Add tests:
            // `test_bind_returns_err_when_port_already_in_use` (server.rs) and
            // `test_start_log_agent_returns_none_when_port_already_in_use` (main.rs).
            tokio::spawn(server.serve());
            info!("log server listening on {AGENT_HOST}:{port}");
        }
        LogsListener::Otlp { port, base } => match OtlpLogsServer::bind(port, handle.clone(), base)
        {
            Ok(server) => {
                if let Ok(addr) = server.local_addr() {
                    info!("OTLP logs server listening on {addr}");
                }
                tokio::spawn(server.serve());
            }
            Err(e) => {
                error!(
                    "failed to bind OTLP logs port {port}, log agent disabled: {e}. \
                    Set a different port in OTEL_EXPORTER_OTLP_ENDPOINT"
                );
                return None;
            }
        },
    }

    let flusher = LogFlusher::new(config, client, handle.clone());
    Some((flusher, handle))
}

/// Records which metrics components are enabled and should be started.
#[derive(Debug, PartialEq)]
struct EnabledMetricsComponents {
    start_metrics_aggregator_and_flusher: bool,
    start_dogstatsd_listener: bool,
    start_instance_metrics_collector: bool,
    start_cpu_metrics_collector: bool,
}

/// Chooses the DogStatsD UDP port; 0 means UDP is off.
///
/// UDP behavior varies depending on named pipe availability/use.
/// On Linux, we depend on UDP. On Windows, we want to use a named pipe.
/// If we are using a named pipe, UDP is off by default. (port=0)
/// If we are using a named pipe AND `DD_DOGSTATSD_PORT` is non-zero and valid,
/// then we also listen on UDP for backwards compatibility with older clients.
fn decide_dogstatsd_port(has_pipe: bool, configured_port: Option<&str>) -> u16 {
    match configured_port.and_then(|port| port.parse::<u16>().ok()) {
        Some(port) => port,
        None if has_pipe => 0,
        None => DEFAULT_DOGSTATSD_PORT,
    }
}

/// Determines which components should be started based on configuration.
///
/// The metrics aggregator and flusher are started together and shared between dogstatsd and enhanced metrics,
/// so they are started if either is enabled.
fn decide_metrics_components(
    dd_use_dogstatsd: bool,
    instance_metric_enabled: bool,
    dd_enhanced_metrics: bool,
) -> EnabledMetricsComponents {
    let start_dogstatsd_listener = dd_use_dogstatsd;
    let start_instance_metrics_collector = instance_metric_enabled;
    let start_cpu_metrics_collector = dd_enhanced_metrics;
    let start_metrics_aggregator_and_flusher =
        start_dogstatsd_listener || start_instance_metrics_collector || start_cpu_metrics_collector;

    EnabledMetricsComponents {
        start_metrics_aggregator_and_flusher,
        start_dogstatsd_listener,
        start_instance_metrics_collector,
        start_cpu_metrics_collector,
    }
}

/// Chooses the server that feeds the log agent: on Azure Functions the OTLP server, on the port of
/// OTEL_EXPORTER_OTLP_ENDPOINT, elsewhere the HTTP intake.
fn decide_logs_listener(
    env_type: &EnvironmentType,
    otlp_endpoint: Option<&str>,
    dd_logs_port: u16,
    base: impl FnOnce() -> BaseFields,
) -> Option<LogsListener> {
    if *env_type != EnvironmentType::AzureFunction {
        return Some(LogsListener::Http { port: dd_logs_port });
    }
    let Some(endpoint) = otlp_endpoint else {
        warn!(
            "OTEL_EXPORTER_OTLP_ENDPOINT is not set, so Azure Functions logs will not be forwarded"
        );
        return None;
    };
    match local_otlp_port(endpoint) {
        Ok(port) => Some(LogsListener::Otlp { port, base: base() }),
        Err(reason) => {
            warn!("OTEL_EXPORTER_OTLP_ENDPOINT cannot be used for the OTLP logs server: {reason}");
            None
        }
    }
}

/// Chooses the port of the OTLP logs server from the Functions host's OTEL_EXPORTER_OTLP_ENDPOINT.
fn local_otlp_port(endpoint: &str) -> Result<u16, &'static str> {
    let url = reqwest::Url::parse(endpoint).map_err(|_| "endpoint is not a valid URL")?;
    if url.scheme() != "http" {
        return Err("endpoint scheme is not http");
    }
    if !matches!(url.host_str(), Some("127.0.0.1" | "localhost")) {
        return Err("endpoint host is not 127.0.0.1 or localhost");
    }
    match url.port() {
        Some(port) if port != 0 => Ok(port),
        _ => Err("endpoint has no port, or port 0 or 80"),
    }
}

/// The log source for application logs depending on the app runtime
fn app_source(worker_runtime: &str) -> Option<&'static str> {
    match worker_runtime {
        "python" => Some("python"),
        "node" => Some("nodejs"),
        "java" => Some("java"),
        "dotnet-isolated" => Some("csharp"),
        _ => None,
    }
}

/// Builds the fields every Azure Functions log entry gets
fn azure_log_base_fields(
    aas_tags: &[(&str, &str)],
    env: impl Fn(&str) -> Option<String>,
) -> BaseFields {
    let non_empty = |name: &str| env(name).filter(|v| !v.is_empty());
    let service = non_empty("DD_SERVICE").or_else(|| non_empty("WEBSITE_SITE_NAME"));

    let mut tags: Vec<String> = aas_tags
        .iter()
        .filter(|(_, value)| !value.is_empty() && *value != azure_app_services::UNKNOWN_VALUE)
        .map(|(key, value)| format!("{key}:{value}"))
        .collect();
    for (tag, value) in [
        ("env", non_empty("DD_ENV")),
        ("version", non_empty("DD_VERSION")),
        ("service", service.clone()),
        ("region", non_empty(azure_app_services::REGION_NAME)),
        ("plan_tier", non_empty(azure_app_services::WEBSITE_SKU)),
        (
            "_dd.serverless_compat_version",
            non_empty("DD_SERVERLESS_COMPAT_VERSION"),
        ),
    ] {
        if let Some(value) = value {
            tags.push(format!("{tag}:{value}"));
        }
    }
    if let Some(dd_tags) = non_empty("DD_TAGS") {
        let dd_tags = config::Tags::from_env_string(&dd_tags);
        let mut extra: Vec<_> = dd_tags.tags().iter().collect();
        extra.sort();
        for (key, value) in extra {
            if !tags.iter().any(|t| t.split(':').next() == Some(key)) {
                tags.push(format!("{key}:{value}"))
            }
        }
    }

    BaseFields {
        service,
        hostname: Some(String::new()),
        source: Some("azurefunction".to_string()),
        app_source: non_empty("FUNCTIONS_WORKER_RUNTIME")
            .as_deref()
            .and_then(app_source)
            .map(String::from),
        tags: (!tags.is_empty()).then(|| tags.join(",")),
    }
}

fn azure_log_base_fields_from_env() -> BaseFields {
    let aas_tags: Vec<(&str, &str)> = azure_app_services::AAS_METADATA_FUNCTION
        .as_ref()
        .map(|metadata| metadata.get_function_tags().collect())
        .unwrap_or_default();

    azure_log_base_fields(&aas_tags, |name| env::var(name).ok())
}

#[cfg(test)]
mod log_agent_integration_tests {
    use datadog_logs_agent::{AggregatorService, IntakeEntry, LogServer, LogServerConfig};

    #[tokio::test]
    async fn test_log_agent_full_pipeline_compiles_and_runs() {
        let (service, handle) = AggregatorService::new();
        tokio::spawn(service.run());

        handle
            .insert_batch(vec![IntakeEntry {
                message: "azure function invoked".to_string(),
                timestamp: 1_700_000_000_000,
                hostname: Some("my-azure-fn".to_string()),
                service: Some("payments".to_string()),
                ddsource: Some("azure-functions".to_string()),
                ddtags: Some("env:prod".to_string()),
                status: Some("info".to_string()),
                attributes: serde_json::Map::new(),
            }])
            .expect("insert_batch");

        let batches = handle.get_batches().await.expect("get_batches");
        assert_eq!(batches.len(), 1);

        let arr: serde_json::Value = serde_json::from_slice(&batches[0]).expect("json");
        assert_eq!(arr[0]["ddsource"], "azure-functions");
        assert_eq!(arr[0]["service"], "payments");

        handle.shutdown().expect("shutdown");
    }

    /// start_log_agent must return None when OPW mode is enabled but the URL is empty.
    #[tokio::test]
    async fn test_opw_empty_url_is_detected() {
        use super::{LogsListener, start_log_agent};
        // Enable OPW mode with a deliberately empty URL — the production guard
        // inside start_log_agent must catch this and return None.
        // SAFETY: test-only, single-threaded setup before any spawned tasks.
        unsafe {
            std::env::set_var("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_ENABLED", "true");
            std::env::set_var("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_URL", "");
        }
        let result = start_log_agent(
            Some("test-key".to_string()),
            None,
            LogsListener::Http { port: 0 },
        );
        // SAFETY: test-only cleanup.
        unsafe {
            std::env::remove_var("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_ENABLED");
            std::env::remove_var("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_URL");
        }
        assert!(
            result.is_none(),
            "start_log_agent must return None when OPW URL is empty"
        );
    }

    /// Full network intake path: entries posted over HTTP to LogServer must
    /// reach the AggregatorService and be retrievable via get_batches.
    /// This mirrors what serverless-compat does when DD_LOGS_ENABLED=true.
    #[tokio::test]
    #[allow(clippy::disallowed_methods, clippy::unwrap_used, clippy::expect_used)]
    async fn test_log_server_network_intake_end_to_end() {
        use tokio::time::{Duration, sleep};

        let (service, handle) = AggregatorService::new();
        tokio::spawn(service.run());

        // Bind :0 to discover a free port, then hand it to LogServer
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let server = LogServer::new(
            LogServerConfig {
                host: "127.0.0.1".into(),
                port,
            },
            handle.clone(),
        );
        tokio::spawn(server.serve());
        sleep(Duration::from_millis(50)).await;

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("http://127.0.0.1:{port}/v1/input"))
            .json(&serde_json::json!([{
                "message":  "lambda function invoked",
                "timestamp": 1_700_000_000_000_i64,
                "ddsource": "lambda",
                "service":  "my-fn"
            }]))
            .send()
            .await
            .expect("POST to log server failed");

        assert_eq!(resp.status(), 200, "server must accept the payload");

        let batches = handle.get_batches().await.expect("get_batches");
        assert_eq!(batches.len(), 1, "one batch expected");
        let arr: serde_json::Value = serde_json::from_slice(&batches[0]).expect("json");
        assert_eq!(arr[0]["message"], "lambda function invoked");
        assert_eq!(arr[0]["ddsource"], "lambda");
        assert_eq!(arr[0]["service"], "my-fn");

        handle.shutdown().expect("shutdown");
    }
}

#[cfg(test)]
mod metrics_components_tests {
    use super::{EnabledMetricsComponents, decide_metrics_components};

    #[test]
    fn test_decide_metrics_components() {
        let cases: &[(bool, bool, bool, EnabledMetricsComponents)] = &[
            (
                false,
                false,
                false,
                EnabledMetricsComponents {
                    start_metrics_aggregator_and_flusher: false,
                    start_dogstatsd_listener: false,
                    start_instance_metrics_collector: false,
                    start_cpu_metrics_collector: false,
                },
            ),
            (
                true,
                false,
                false,
                EnabledMetricsComponents {
                    start_metrics_aggregator_and_flusher: true,
                    start_dogstatsd_listener: true,
                    start_instance_metrics_collector: false,
                    start_cpu_metrics_collector: false,
                },
            ),
            (
                false,
                true,
                false,
                EnabledMetricsComponents {
                    start_metrics_aggregator_and_flusher: true,
                    start_dogstatsd_listener: false,
                    start_instance_metrics_collector: true,
                    start_cpu_metrics_collector: false,
                },
            ),
            (
                true,
                true,
                false,
                EnabledMetricsComponents {
                    start_metrics_aggregator_and_flusher: true,
                    start_dogstatsd_listener: true,
                    start_instance_metrics_collector: true,
                    start_cpu_metrics_collector: false,
                },
            ),
            (
                false,
                true,
                true,
                EnabledMetricsComponents {
                    start_metrics_aggregator_and_flusher: true,
                    start_dogstatsd_listener: false,
                    start_instance_metrics_collector: true,
                    start_cpu_metrics_collector: true,
                },
            ),
            (
                true,
                true,
                true,
                EnabledMetricsComponents {
                    start_metrics_aggregator_and_flusher: true,
                    start_dogstatsd_listener: true,
                    start_instance_metrics_collector: true,
                    start_cpu_metrics_collector: true,
                },
            ),
        ];

        for (dogstatsd, instance, enhanced, expected) in cases {
            let actual = decide_metrics_components(*dogstatsd, *instance, *enhanced);
            assert_eq!(
                &actual, expected,
                "case (dd_use_dogstatsd={dogstatsd}, instance_metric_enabled={instance}, dd_enhanced_metrics={enhanced})"
            );
        }
    }
}

#[cfg(test)]
mod dogstatsd_port_tests {
    use super::{DEFAULT_DOGSTATSD_PORT, decide_dogstatsd_port};

    #[test]
    fn test_decide_dogstatsd_port() {
        let cases: &[(bool, Option<&str>, u16)] = &[
            // Without a pipe, UDP is the only transport.
            (false, None, DEFAULT_DOGSTATSD_PORT),
            (false, Some("18125"), 18125),
            (false, Some("not-a-port"), DEFAULT_DOGSTATSD_PORT),
            // With a pipe, UDP stays off unless a port is set, so this binary doesn't take
            // 8125 from a neighbor without a pipe.
            (true, None, 0),
            (true, Some("not-a-port"), 0),
            (true, Some("8125"), 8125),
            (true, Some("0"), 0),
        ];

        for (has_pipe, configured_port, expected) in cases {
            assert_eq!(
                decide_dogstatsd_port(*has_pipe, *configured_port),
                *expected,
                "case (has_pipe={has_pipe}, DD_DOGSTATSD_PORT={configured_port:?})"
            );
        }
    }
}

#[cfg(test)]
mod otlp_port_tests {
    use super::{BaseFields, EnvironmentType, LogsListener, decide_logs_listener, local_otlp_port};

    #[test]
    fn test_local_otlp_port() {
        let cases: &[(&str, Option<u16>)] = &[
            ("http://127.0.0.1:4317", Some(4317)),
            ("http://localhost:4318", Some(4318)),
            // No port: the host's exporter would use the scheme default, which we cannot serve
            ("http://127.0.0.1", None),
            ("http://127.0.0.1:80", None),
            // Port 0 would bind a random port that nobody knows
            ("http://127.0.0.1:0", None),
            ("not a url", None),
            ("http://collector:4317", None),
            // The server does not serve TLS
            ("https://127.0.0.1:4317", None),
        ];

        for (endpoint, expected) in cases {
            assert_eq!(
                local_otlp_port(endpoint).ok(),
                *expected,
                "case OTEL_EXPORTER_OTLP_ENDPOINT={endpoint:?}"
            );
        }
    }

    #[test]
    fn test_logs_listener() {
        use EnvironmentType::{AzureFunction, AzureSpringApp, CloudFunction};
        // (environment, OTEL_EXPORTER_OTLP_ENDPOINT, expected listener and port)
        let cases = [
            (
                AzureFunction,
                Some("http://127.0.0.1:4317"),
                Some(("otlp", 4317)),
            ),
            (AzureFunction, None, None),
            (AzureFunction, Some("http://collector:4317"), None),
            (
                AzureSpringApp,
                Some("http://127.0.0.1:4317"),
                Some(("http", 10517)),
            ),
            (CloudFunction, None, Some(("http", 10517))),
        ];
        for (env_type, endpoint, expected) in cases {
            let actual = decide_logs_listener(&env_type, endpoint, 10517, BaseFields::default).map(
                |listener| match listener {
                    LogsListener::Http { port } => ("http", port),
                    LogsListener::Otlp { port, .. } => ("otlp", port),
                },
            );
            assert_eq!(actual, expected, "{env_type:?}, endpoint {endpoint:?}");
        }
    }
}

#[cfg(test)]
mod azure_log_base_fields_tests {
    use super::{app_source, azure_log_base_fields};

    struct Case {
        name: &'static str,
        aas_tags: &'static [(&'static str, &'static str)],
        env: &'static [(&'static str, &'static str)],
        service: Option<&'static str>,
        app_source: Option<&'static str>,
        tags: Option<&'static str>,
    }

    #[test]
    fn test_app_source() {
        let cases = [
            ("python", Some("python")),
            ("node", Some("nodejs")),
            ("java", Some("java")),
            ("dotnet-isolated", Some("csharp")),
            ("powershell", None),
            ("", None),
        ];
        for (runtime, expected) in cases {
            assert_eq!(app_source(runtime), expected, "runtime {runtime:?}");
        }
    }

    #[test]
    fn test_azure_log_base_fields() {
        let cases = [
            Case {
                name: "everything set; unknown and empty aas values are dropped",
                aas_tags: &[
                    ("aas.resource.id", "/subscriptions/s/resourcegroups/rg"),
                    ("aas.site.name", "app"),
                    ("aas.site.type", "unknown"),
                    ("aas.site.kind", ""),
                ],
                env: &[
                    ("DD_SERVICE", "svc"),
                    ("WEBSITE_SITE_NAME", "site"),
                    ("DD_ENV", "prod"),
                    ("DD_VERSION", "1.2"),
                    ("DD_SERVERLESS_COMPAT_VERSION", "0.9"),
                    ("FUNCTIONS_WORKER_RUNTIME", "node"),
                    ("REGION_NAME", "eastus"),
                    ("WEBSITE_SKU", "ElasticPremium"),
                ],
                service: Some("svc"),
                app_source: Some("nodejs"),
                tags: Some(
                    "aas.resource.id:/subscriptions/s/resourcegroups/rg,aas.site.name:app,\
                     env:prod,version:1.2,service:svc,region:eastus,plan_tier:ElasticPremium,\
                     _dd.serverless_compat_version:0.9",
                ),
            },
            Case {
                name: "service falls back to the site name; empty values are ignored",
                aas_tags: &[],
                env: &[
                    ("WEBSITE_SITE_NAME", "site"),
                    ("DD_ENV", ""),
                    ("REGION_NAME", ""),
                ],
                service: Some("site"),
                app_source: None,
                tags: Some("service:site"),
            },
            Case {
                name: "DD_TAGS adds tags, keys already set win, invalid entries are dropped",
                aas_tags: &[("aas.site.name", "app")],
                env: &[
                    ("DD_ENV", "prod"),
                    (
                        "DD_TAGS",
                        "team:x env:dev aas.site.name:other, alpha:y, bad:a:b nocolon",
                    ),
                ],
                service: None,
                app_source: None,
                tags: Some("aas.site.name:app,env:prod,alpha:y,team:x"),
            },
            Case {
                name: "nothing set",
                aas_tags: &[],
                env: &[],
                service: None,
                app_source: None,
                tags: None,
            },
        ];
        for case in cases {
            let base = azure_log_base_fields(case.aas_tags, |key| {
                case.env
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            });
            assert_eq!(
                base.service.as_deref(),
                case.service,
                "{}: service",
                case.name
            );
            assert_eq!(
                base.app_source.as_deref(),
                case.app_source,
                "{}: app_source",
                case.name
            );
            assert_eq!(base.tags.as_deref(), case.tags, "{}: tags", case.name);
            assert_eq!(
                base.source.as_deref(),
                Some("azurefunction"),
                "{}: source",
                case.name
            );
        }
    }
}
