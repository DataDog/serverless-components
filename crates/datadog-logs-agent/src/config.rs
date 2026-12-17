// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use crate::constants::{DEFAULT_COMPRESSION_LEVEL, DEFAULT_FLUSH_TIMEOUT_SECS, DEFAULT_SITE};
use crate::logs_additional_endpoint::{LogsAdditionalEndpoint, parse_additional_endpoints};

/// Controls where and how logs are shipped.
#[derive(Debug, Clone)]
pub enum Destination {
    /// Ship to Datadog Logs API.
    /// Endpoint: `https://http-intake.logs.{site}/api/v2/logs`
    /// Headers: `DD-API-KEY`, `DD-PROTOCOL: agent-json`, optionally `Content-Encoding: zstd`
    Datadog,

    /// Ship to an Observability Pipelines Worker.
    /// Endpoint: the provided URL.
    /// Headers: `DD-API-KEY` only. Compression is always disabled for OPW.
    ObservabilityPipelinesWorker { url: String },

    /// Ship to a Datadog Logs intake at a full URL (the Agent's `logs_dd_url`), with the same
    /// headers and compression as [`Destination::Datadog`].
    DatadogUrl { url: String },
}

/// The compression applied to a batch when `use_compression` is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressionKind {
    /// `Content-Encoding: zstd`, at `compression_level`.
    #[default]
    Zstd,
    /// `Content-Encoding: gzip`, at `compression_level` clamped to 0..=9.
    Gzip,
}

/// Request details that differ between the Agents built on this crate. The default is this
/// crate's own format: zstd, `DD-PROTOCOL: agent-json` on Datadog intakes and nothing else.
#[derive(Debug, Clone)]
pub struct IntakeFormat {
    /// The compression used when `use_compression` is on.
    pub compression_kind: CompressionKind,
    /// The `DD-PROTOCOL` header for Datadog intakes; `None` leaves it out.
    pub protocol: Option<String>,
    /// Headers sent with every request, to every endpoint.
    pub headers: Vec<(String, String)>,
    /// Send `Content-Encoding: identity` with uncompressed batches.
    pub identity_encoding: bool,
    /// Send `dd-message-timestamp` (the batch's last log `timestamp`) and
    /// `dd-current-timestamp` (when the request is built), both in ms.
    pub timestamp_headers: bool,
}

impl Default for IntakeFormat {
    fn default() -> Self {
        Self {
            compression_kind: CompressionKind::Zstd,
            protocol: Some("agent-json".to_string()),
            headers: Vec::new(),
            identity_encoding: false,
            timestamp_headers: false,
        }
    }
}

/// Configuration for [`LogFlusher`](crate::flusher::LogFlusher).
#[derive(Debug, Clone)]
pub struct LogFlusherConfig {
    /// Datadog API key.
    pub api_key: String,

    /// Datadog site (e.g. "datadoghq.com", "datadoghq.eu").
    pub site: String,

    /// Flusher mode — Datadog vs Observability Pipelines Worker.
    pub mode: Destination,

    /// Additional Datadog intake endpoints to ship each batch to in parallel.
    /// Each endpoint uses its own API key and full intake URL.
    pub additional_endpoints: Vec<LogsAdditionalEndpoint>,

    /// Enable compression (ignored in OPW mode, which is always uncompressed).
    pub use_compression: bool,

    /// Compression level (ignored when `use_compression` is false).
    pub compression_level: i32,

    /// Per-request timeout.
    pub flush_timeout: Duration,

    /// Compression kind and headers; see [`IntakeFormat`].
    pub format: IntakeFormat,
}

impl LogFlusherConfig {
    /// Build a config from environment variables, falling back to sensible defaults.
    ///
    /// | Variable | Default |
    /// |---|---|
    /// | `DD_API_KEY` | `""` |
    /// | `DD_SITE` | `datadoghq.com` |
    /// | `DD_LOGS_CONFIG_USE_COMPRESSION` | `true` |
    /// | `DD_LOGS_CONFIG_COMPRESSION_LEVEL` | `3` |
    /// | `DD_FLUSH_TIMEOUT` | `5` (seconds) |
    /// | `DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_ENABLED` | `false` |
    /// | `DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_URL` | (none) |
    #[must_use]
    pub fn from_env() -> Self {
        let api_key = std::env::var("DD_API_KEY").unwrap_or_default();
        let site = std::env::var("DD_SITE").unwrap_or_else(|_| DEFAULT_SITE.to_string());

        let use_compression = std::env::var("DD_LOGS_CONFIG_USE_COMPRESSION")
            .map(|v| v.to_lowercase() != "false")
            .unwrap_or(true);

        let compression_level = std::env::var("DD_LOGS_CONFIG_COMPRESSION_LEVEL")
            .ok()
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or(DEFAULT_COMPRESSION_LEVEL);

        let flush_timeout_secs = std::env::var("DD_FLUSH_TIMEOUT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_FLUSH_TIMEOUT_SECS);

        let opw_enabled = std::env::var("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_ENABLED")
            .map(|v| v.to_lowercase() == "true")
            .unwrap_or(false);

        let mode = if opw_enabled {
            let url =
                std::env::var("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_URL").unwrap_or_default();
            if url.is_empty() {
                tracing::warn!(
                    "OPW mode enabled but DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_URL is not set — log flush will fail"
                );
            }
            Destination::ObservabilityPipelinesWorker { url }
        } else {
            Destination::Datadog
        };

        Self {
            api_key,
            site,
            mode,
            additional_endpoints: std::env::var("DD_LOGS_CONFIG_ADDITIONAL_ENDPOINTS")
                .map(|v| parse_additional_endpoints(&v))
                .unwrap_or_default(),
            use_compression,
            compression_level,
            flush_timeout: Duration::from_secs(flush_timeout_secs),
            format: IntakeFormat::default(),
        }
    }
}
