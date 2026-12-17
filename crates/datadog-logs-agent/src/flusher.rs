// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::io::Write as _;

use futures::future::join_all;
use reqwest::Client;
use tracing::{debug, error, warn};
use zstd::stream::write::Encoder;

use crate::aggregator::AggregatorHandle;
use crate::config::{CompressionKind, Destination, LogFlusherConfig};
use crate::errors::FlushError;

/// Maximum number of send attempts before giving up on a batch.
const MAX_FLUSH_ATTEMPTS: u32 = 3;

/// Drains log batches from an [`AggregatorHandle`] and ships them to Datadog.
#[derive(Clone)]
pub struct LogFlusher {
    config: LogFlusherConfig,
    client: Client,
    aggregator_handle: AggregatorHandle,
}

impl LogFlusher {
    /// Create a new flusher.
    ///
    /// The `client` **must** be built via
    /// [`datadog_fips::reqwest_adapter::create_reqwest_client_builder`] to ensure
    /// FIPS-compliant TLS. Never use `reqwest::Client::builder()` directly.
    pub fn new(
        config: LogFlusherConfig,
        client: Client,
        aggregator_handle: AggregatorHandle,
    ) -> Self {
        Self {
            config,
            client,
            aggregator_handle,
        }
    }

    /// Drain the aggregator, ship all pending batches to Datadog, and redrive any
    /// builders that failed transiently in the previous invocation.
    ///
    /// # Arguments
    ///
    /// * `retry_requests` — builders returned by a previous `flush` call that
    ///   exhausted their per-invocation retry budget. They are re-sent before
    ///   draining new batches from the aggregator.
    ///
    /// # Returns
    ///
    /// A vec of `RequestBuilder`s that still failed after all in-call retries.
    /// The caller should pass these back on the next invocation to re-attempt
    /// delivery. An empty vec means every batch was delivered successfully
    /// (or encountered a permanent error and was dropped — those are logged).
    ///
    /// Failures on additional endpoints are logged as warnings but their
    /// builders are not included in the returned vec (best-effort delivery).
    pub async fn flush(
        &self,
        retry_requests: Vec<reqwest::RequestBuilder>,
    ) -> Vec<reqwest::RequestBuilder> {
        let mut failed: Vec<reqwest::RequestBuilder> = Vec::new();

        // Redrive builders that failed transiently in the previous invocation.
        if !retry_requests.is_empty() {
            debug!(
                "redriving {} log builder(s) from previous flush",
                retry_requests.len()
            );
        }
        let retry_futures = retry_requests
            .into_iter()
            .map(|builder| async move { self.send_with_retry(builder).await.err() });
        for b in join_all(retry_futures).await.into_iter().flatten() {
            failed.push(*b);
        }

        // Drain new batches from the aggregator.
        let batches = match self.aggregator_handle.get_batches().await {
            Ok(b) => b,
            Err(e) => {
                error!("failed to retrieve log batches from aggregator: {e}");
                return failed;
            }
        };

        if batches.is_empty() {
            debug!("no log batches to flush");
            return failed;
        }

        debug!("flushing {} log batch(es)", batches.len());

        let (primary_url, primary_use_compression) = self.resolve_endpoint();

        let batch_futures = batches.iter().map(|batch| {
            let primary_url = primary_url.clone();
            async move {
                // Primary endpoint — failures are tracked for cross-invocation retry.
                let is_primary_datadog = !matches!(
                    self.config.mode,
                    Destination::ObservabilityPipelinesWorker { .. }
                );
                let primary_result = self
                    .ship_batch(batch, &primary_url, primary_use_compression, &self.config.api_key, is_primary_datadog)
                    .await;

                // Additional endpoints — best-effort; failures are only logged.
                // Additional endpoints are always Datadog intakes regardless of the
                // primary destination, so DD-PROTOCOL: agent-json is always required.
                // They use config.use_compression independently of the primary: OPW
                // primaries disable compression for themselves but Datadog extras
                // should still honour DD_LOGS_CONFIG_USE_COMPRESSION.
                let extra_futures = self.config.additional_endpoints.iter().map(|endpoint| {
                    let url = endpoint.url.clone();
                    let api_key = endpoint.api_key.clone();
                    async move {
                        if self
                            .ship_batch(batch, &url, self.config.use_compression, &api_key, true)
                            .await
                            .is_err()
                        {
                            warn!(
                                "failed to ship log batch to additional endpoint {url} after all retries"
                            );
                        }
                    }
                });
                join_all(extra_futures).await;

                primary_result
            }
        });

        for result in join_all(batch_futures).await {
            if let Err(b) = result {
                failed.push(*b);
            }
        }

        failed
    }

    fn resolve_endpoint(&self) -> (String, bool) {
        match &self.config.mode {
            Destination::Datadog => {
                let url = format!("https://http-intake.logs.{}/api/v2/logs", self.config.site);
                (url, self.config.use_compression)
            }
            Destination::ObservabilityPipelinesWorker { url } => {
                // OPW does not support compression
                (url.clone(), false)
            }
            Destination::DatadogUrl { url } => (url.clone(), self.config.use_compression),
        }
    }

    async fn ship_batch(
        &self,
        batch: &[u8],
        url: &str,
        compress: bool,
        api_key: &str,
        is_datadog_intake: bool,
    ) -> Result<(), Box<reqwest::RequestBuilder>> {
        let format = &self.config.format;
        let (body, content_encoding) = if compress {
            let compressed = match format.compression_kind {
                CompressionKind::Zstd => {
                    compress_zstd(batch, self.config.compression_level).map(|c| (c, "zstd"))
                }
                CompressionKind::Gzip => {
                    compress_gzip(batch, self.config.compression_level).map(|c| (c, "gzip"))
                }
            };
            match compressed {
                Ok((compressed, encoding)) => (compressed, Some(encoding)),
                Err(e) => {
                    warn!("failed to compress log batch, sending uncompressed: {e}");
                    (batch.to_vec(), None)
                }
            }
        } else {
            (batch.to_vec(), None)
        };
        let content_encoding = content_encoding.or(format.identity_encoding.then_some("identity"));

        let mut req = self
            .client
            .post(url)
            .timeout(self.config.flush_timeout)
            .header("DD-API-KEY", api_key)
            .header("Content-Type", "application/json");

        for (name, value) in &format.headers {
            req = req.header(name.as_str(), value.as_str());
        }

        if is_datadog_intake && let Some(protocol) = &format.protocol {
            req = req.header("DD-PROTOCOL", protocol.as_str());
        }

        if let Some(enc) = content_encoding {
            req = req.header("Content-Encoding", enc);
        }

        if format.timestamp_headers {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or_default();
            req = req
                .header("dd-message-timestamp", last_timestamp(batch).to_string())
                .header("dd-current-timestamp", now.to_string());
        }

        let req = req.body(body);
        self.send_with_retry(req).await
    }

    /// Send `builder`, retrying transient failures up to `MAX_FLUSH_ATTEMPTS`.
    ///
    /// # Returns
    ///
    /// * `Ok(())` — success **or** a permanent error (no point retrying; already
    ///   logged at `warn!`).
    /// * `Err(Box<builder>)` — all attempts exhausted on a transient error. The
    ///   original builder is returned (boxed) so the caller can retry it next invocation.
    async fn send_with_retry(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<(), Box<reqwest::RequestBuilder>> {
        let mut attempts: u32 = 0;

        loop {
            attempts += 1;

            let cloned = match builder.try_clone() {
                Some(b) => b,
                None => {
                    // Streaming body — can't clone, can't retry.
                    warn!("log batch request is not cloneable; dropping batch");
                    return Ok(());
                }
            };

            match cloned.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    // Drain the body so the underlying TCP connection is
                    // returned to the pool rather than held in CLOSE_WAIT.
                    let _ = resp.bytes().await;

                    if status.is_success() {
                        debug!("log batch accepted: {status}");
                        return Ok(());
                    }

                    // Retryable 4xx: treat like transient server errors and
                    // fall through to the retry loop below.
                    // 408 = Request Timeout (transient network condition)
                    // 425 = Too Early (TLS 0-RTT replay rejection)
                    // 429 = Too Many Requests (intake rate-limiting)
                    //
                    // TODO: for 429, parse the `Retry-After` response header
                    // and sleep for the indicated duration before retrying
                    // instead of retrying immediately, to avoid hammering the
                    // intake endpoint while it is still rate-limiting us.
                    let retryable_4xx = matches!(status.as_u16(), 408 | 425 | 429);

                    // Permanent client errors — stop immediately, do not retry.
                    if status.as_u16() >= 400 && status.as_u16() < 500 && !retryable_4xx {
                        warn!("permanent error from logs intake: {status}; dropping batch");
                        return Ok(());
                    }

                    // Transient server errors — fall through to retry.
                    warn!(
                        "transient error from logs intake: {status} (attempt {attempts}/{MAX_FLUSH_ATTEMPTS})"
                    );
                }
                Err(e) => {
                    warn!(
                        "network error sending log batch (attempt {attempts}/{MAX_FLUSH_ATTEMPTS}): {e}"
                    );
                }
            }

            if attempts >= MAX_FLUSH_ATTEMPTS {
                warn!("log batch failed after {attempts} attempts; will retry next flush");
                return Err(Box::new(builder));
            }
        }
    }
}

fn compress_zstd(data: &[u8], level: i32) -> Result<Vec<u8>, FlushError> {
    let mut encoder =
        Encoder::new(Vec::new(), level).map_err(|e| FlushError::Compression(e.to_string()))?;
    encoder
        .write_all(data)
        .map_err(|e| FlushError::Compression(e.to_string()))?;
    encoder
        .finish()
        .map_err(|e| FlushError::Compression(e.to_string()))
}

/// gzip at `level` clamped to 0..=9, as the Go Agent's gzip compressor does.
fn compress_gzip(data: &[u8], level: i32) -> Result<Vec<u8>, FlushError> {
    let level = u32::try_from(level.clamp(0, 9)).unwrap_or(6);
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(level));
    encoder
        .write_all(data)
        .map_err(|e| FlushError::Compression(e.to_string()))?;
    encoder
        .finish()
        .map_err(|e| FlushError::Compression(e.to_string()))
}

/// The `timestamp` of the last log in a serialized batch, or 0. The key can't occur inside a
/// JSON string: there its closing quote would be escaped.
fn last_timestamp(batch: &[u8]) -> i64 {
    const KEY: &[u8] = b"\"timestamp\":";
    let Some(at) = batch.windows(KEY.len()).rposition(|w| w == KEY) else {
        return 0;
    };
    let digits: Vec<u8> = batch[at + KEY.len()..]
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .take_while(|b| b.is_ascii_digit() || *b == b'-')
        .collect();
    std::str::from_utf8(&digits)
        .ok()
        .and_then(|d| d.parse().ok())
        .unwrap_or_default()
}

#[cfg(test)]
// Tests use plain reqwest client to connect to local mock server
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::aggregator::AggregatorService;
    use crate::config::{CompressionKind, Destination, LogFlusherConfig};
    use crate::intake_entry::IntakeEntry;
    use crate::logs_additional_endpoint::LogsAdditionalEndpoint;
    use mockito::Matcher;
    use std::time::Duration;

    fn make_entry(msg: &str) -> IntakeEntry {
        IntakeEntry::from_message(msg, 1_700_000_000_000)
    }

    fn config_for_mock(mock_url: &str) -> LogFlusherConfig {
        // Use OPW mode pointing at the mock server to avoid HTTPS
        LogFlusherConfig {
            api_key: "test-api-key".to_string(),
            site: "datadoghq.com".to_string(),
            mode: Destination::ObservabilityPipelinesWorker {
                url: format!("{mock_url}/api/v2/logs"),
            },
            additional_endpoints: Vec::new(),
            use_compression: false,
            compression_level: 3,
            flush_timeout: Duration::from_secs(5),
            format: crate::config::IntakeFormat::default(),
        }
    }

    #[tokio::test]
    async fn test_flush_empty_aggregator_does_not_call_api() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        // Server with no routes — any request would cause test failure
        let mock_server = mockito::Server::new_async().await;
        let config = config_for_mock(&mock_server.url());
        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle);

        assert!(
            flusher.flush(vec![]).await.is_empty(),
            "empty flush should succeed"
        );
        // No mock assertions needed — absence of request is the assertion
    }

    #[tokio::test]
    async fn test_flush_sends_post_with_api_key_header() {
        // Verify that Datadog mode sends both DD-API-KEY and DD-PROTOCOL:
        // agent-json headers. We call ship_batch directly to bypass
        // resolve_endpoint (which builds an HTTPS URL incompatible with the
        // HTTP mock server).
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut mock_server = mockito::Server::new_async().await;
        let mock = mock_server
            .mock("POST", "/api/v2/logs")
            .match_header("DD-API-KEY", "test-api-key")
            .match_header("DD-PROTOCOL", "agent-json")
            .with_status(202)
            .create_async()
            .await;

        let config = LogFlusherConfig {
            api_key: "test-api-key".to_string(),
            site: "datadoghq.com".to_string(),
            mode: Destination::Datadog,
            additional_endpoints: Vec::new(),
            use_compression: false,
            compression_level: 3,
            flush_timeout: Duration::from_secs(5),
            format: crate::config::IntakeFormat::default(),
        };

        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle);

        // Call ship_batch directly to use the mock server's HTTP URL instead
        // of the HTTPS URL that resolve_endpoint would produce.
        let url = format!("{}/api/v2/logs", mock_server.url());
        let batch = b"[{\"message\":\"test\"}]";
        flusher
            .ship_batch(batch, &url, false, "test-api-key", true)
            .await
            .expect("ship_batch should succeed");

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_flush_opw_mode_omits_dd_protocol_header() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut mock_server = mockito::Server::new_async().await;
        let opw_url = format!("{}/logs", mock_server.url());

        // Verify DD-PROTOCOL is NOT present in OPW requests
        let mock = mock_server
            .mock("POST", "/logs")
            .match_header("DD-API-KEY", "test-api-key")
            .match_header("DD-PROTOCOL", Matcher::Missing)
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let config = LogFlusherConfig {
            api_key: "test-api-key".to_string(),
            site: "unused".to_string(),
            mode: Destination::ObservabilityPipelinesWorker { url: opw_url },
            additional_endpoints: Vec::new(),
            use_compression: false,
            compression_level: 3,
            flush_timeout: Duration::from_secs(5),
            format: crate::config::IntakeFormat::default(),
        };

        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());

        handle
            .insert_batch(vec![make_entry("opw log")])
            .expect("insert");
        let result = flusher.flush(vec![]).await;
        assert!(result.is_empty(), "OPW flush should return empty on 200");
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_flush_datadog_url_mode_sends_compressed_with_dd_protocol() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut mock_server = mockito::Server::new_async().await;
        let mock = mock_server
            .mock("POST", "/prefix/api/v2/logs")
            .match_header("DD-API-KEY", "test-api-key")
            .match_header("DD-PROTOCOL", "agent-json")
            .match_header("Content-Encoding", "zstd")
            .with_status(202)
            .expect(1)
            .create_async()
            .await;

        let config = LogFlusherConfig {
            mode: Destination::DatadogUrl {
                url: format!("{}/prefix/api/v2/logs", mock_server.url()),
            },
            use_compression: true,
            ..config_for_mock(&mock_server.url())
        };
        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());

        handle
            .insert_batch(vec![make_entry("log")])
            .expect("insert");
        assert!(flusher.flush(vec![]).await.is_empty());
        mock.assert_async().await;
    }

    /// When the primary destination is OPW, additional endpoints are still Datadog
    /// intakes and must receive the `DD-PROTOCOL: agent-json` header.
    #[tokio::test]
    async fn test_opw_primary_additional_endpoint_receives_dd_protocol_header() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut primary = mockito::Server::new_async().await;
        let mut extra = mockito::Server::new_async().await;

        // OPW primary must NOT have DD-PROTOCOL header
        let _primary_mock = primary
            .mock("POST", "/logs")
            .match_header("DD-PROTOCOL", Matcher::Missing)
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        // Additional endpoint (Datadog intake) MUST have DD-PROTOCOL header
        let extra_mock = extra
            .mock("POST", "/extra")
            .match_header("DD-PROTOCOL", "agent-json")
            .with_status(202)
            .expect(1)
            .create_async()
            .await;

        let config = LogFlusherConfig {
            api_key: "key".to_string(),
            site: "datadoghq.com".to_string(),
            mode: Destination::ObservabilityPipelinesWorker {
                url: format!("{}/logs", primary.url()),
            },
            additional_endpoints: vec![LogsAdditionalEndpoint {
                api_key: "extra-key".to_string(),
                url: format!("{}/extra", extra.url()),
                is_reliable: true,
            }],
            use_compression: false,
            compression_level: 3,
            flush_timeout: Duration::from_secs(5),
            format: crate::config::IntakeFormat::default(),
        };

        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());
        handle
            .insert_batch(vec![make_entry("test")])
            .expect("insert");

        assert!(flusher.flush(vec![]).await.is_empty());
        extra_mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_flush_does_not_retry_on_403() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut mock_server = mockito::Server::new_async().await;
        // expect(1) means exactly one call — if retried, the test will fail
        let mock = mock_server
            .mock("POST", "/api/v2/logs")
            .with_status(403)
            .expect(1)
            .create_async()
            .await;

        let config = config_for_mock(&mock_server.url());
        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());

        handle
            .insert_batch(vec![make_entry("log")])
            .expect("insert");
        let result = flusher.flush(vec![]).await;
        // 403 is a permanent error — the batch is dropped, no builder to retry.
        assert!(
            result.is_empty(),
            "403 is a permanent error; no builder to retry"
        );
        mock.assert_async().await;
    }

    /// 429 (Too Many Requests) is a retryable 4xx — the retry loop must
    /// continue rather than short-circuiting with a permanent failure.
    #[tokio::test]
    async fn test_flush_retries_on_429_then_succeeds() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut mock_server = mockito::Server::new_async().await;
        // First call → 429, second call → 200
        let _throttled = mock_server
            .mock("POST", "/api/v2/logs")
            .with_status(429)
            .expect(1)
            .create_async()
            .await;
        let _ok = mock_server
            .mock("POST", "/api/v2/logs")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let config = config_for_mock(&mock_server.url());
        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());

        handle
            .insert_batch(vec![make_entry("throttled log")])
            .expect("insert");
        let result = flusher.flush(vec![]).await;
        assert!(result.is_empty(), "should succeed after 429 retry");
    }

    #[tokio::test]
    async fn test_flush_retries_on_5xx_then_succeeds() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut mock_server = mockito::Server::new_async().await;
        // First call → 500, second call → 202
        let _fail_mock = mock_server
            .mock("POST", "/api/v2/logs")
            .with_status(500)
            .expect(1)
            .create_async()
            .await;
        let _ok_mock = mock_server
            .mock("POST", "/api/v2/logs")
            .with_status(202)
            .expect(1)
            .create_async()
            .await;

        let config = config_for_mock(&mock_server.url());
        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());

        handle
            .insert_batch(vec![make_entry("log")])
            .expect("insert");
        let result = flusher.flush(vec![]).await;
        assert!(result.is_empty(), "should succeed on second attempt");
    }

    /// All additional endpoints receive the same batch when flush() is called.
    #[tokio::test]
    async fn test_additional_endpoints_all_receive_batch() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut primary = mockito::Server::new_async().await;
        let mut extra1 = mockito::Server::new_async().await;
        let mut extra2 = mockito::Server::new_async().await;

        let primary_mock = primary
            .mock("POST", "/api/v2/logs")
            .with_status(202)
            .expect(1)
            .create_async()
            .await;
        let extra1_mock = extra1
            .mock("POST", "/extra")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;
        let extra2_mock = extra2
            .mock("POST", "/extra")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let config = LogFlusherConfig {
            api_key: "key".to_string(),
            site: "datadoghq.com".to_string(),
            mode: Destination::ObservabilityPipelinesWorker {
                url: format!("{}/api/v2/logs", primary.url()),
            },
            additional_endpoints: vec![
                LogsAdditionalEndpoint {
                    api_key: "extra-key-1".to_string(),
                    url: format!("{}/extra", extra1.url()),
                    is_reliable: true,
                },
                LogsAdditionalEndpoint {
                    api_key: "extra-key-2".to_string(),
                    url: format!("{}/extra", extra2.url()),
                    is_reliable: true,
                },
            ],
            use_compression: false,
            compression_level: 3,
            flush_timeout: Duration::from_secs(5),
            format: crate::config::IntakeFormat::default(),
        };

        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());
        handle.insert_batch(vec![make_entry("hi")]).expect("insert");

        assert!(flusher.flush(vec![]).await.is_empty());
        primary_mock.assert_async().await;
        extra1_mock.assert_async().await;
        extra2_mock.assert_async().await;
    }

    /// Additional endpoints are dispatched concurrently: if they were sequential,
    /// two endpoints each waiting at a Barrier(2) would deadlock — only concurrent
    /// dispatch lets both handlers reach the barrier simultaneously.
    #[tokio::test]
    async fn test_additional_endpoints_dispatched_concurrently() {
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;
        use tokio::sync::Barrier;

        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let barrier = Arc::new(Barrier::new(2));

        // Spawn a minimal HTTP server that waits at the barrier before
        // responding, so both must be in-flight at the same time to complete.
        async fn serve_once(barrier: Arc<Barrier>) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                barrier.wait().await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
            format!("http://127.0.0.1:{}/logs", addr.port())
        }

        let url1 = serve_once(barrier.clone()).await;
        let url2 = serve_once(barrier.clone()).await;

        let mut primary = mockito::Server::new_async().await;
        let _primary_mock = primary
            .mock("POST", "/api/v2/logs")
            .with_status(202)
            .create_async()
            .await;

        let config = LogFlusherConfig {
            api_key: "key".to_string(),
            site: "datadoghq.com".to_string(),
            mode: Destination::ObservabilityPipelinesWorker {
                url: format!("{}/api/v2/logs", primary.url()),
            },
            additional_endpoints: vec![
                LogsAdditionalEndpoint {
                    api_key: "extra-key-1".to_string(),
                    url: url1,
                    is_reliable: true,
                },
                LogsAdditionalEndpoint {
                    api_key: "extra-key-2".to_string(),
                    url: url2,
                    is_reliable: true,
                },
            ],
            use_compression: false,
            compression_level: 3,
            flush_timeout: Duration::from_secs(5),
            format: crate::config::IntakeFormat::default(),
        };

        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());
        handle
            .insert_batch(vec![make_entry("concurrent")])
            .expect("insert");

        assert!(flusher.flush(vec![]).await.is_empty());
    }

    /// A builder returned by `flush` can be redriven on the next call.
    ///
    /// The mock fails on the first 3 attempts (exhausting the per-invocation
    /// retry budget), then succeeds on the 4th attempt (the next invocation).
    /// This proves the cross-invocation retry path end-to-end.
    #[tokio::test]
    async fn test_cross_invocation_retry_delivers_on_redrive() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut mock_server = mockito::Server::new_async().await;
        // First 3 calls: transient 503 → exhausts per-invocation retry budget
        let _fail_mock = mock_server
            .mock("POST", "/api/v2/logs")
            .with_status(503)
            .expect(3)
            .create_async()
            .await;
        // 4th call: redriven on the next flush → succeeds
        let _ok_mock = mock_server
            .mock("POST", "/api/v2/logs")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let config = config_for_mock(&mock_server.url());
        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());
        handle
            .insert_batch(vec![make_entry("retry-me")])
            .expect("insert");

        // First flush: all 3 attempts fail → returns the builder for retry.
        let failed = flusher.flush(vec![]).await;
        assert_eq!(failed.len(), 1, "one builder should be returned for retry");

        // Second flush: aggregator is empty; redrives the failed builder → succeeds.
        let result = flusher.flush(failed).await;
        assert!(
            result.is_empty(),
            "redriven builder should succeed on the next invocation"
        );
    }

    /// When the primary is OPW (compression disabled for OPW transport) and
    /// `use_compression` is true, additional Datadog endpoints must still
    /// receive `Content-Encoding: zstd` — they are Datadog intakes and honour
    /// `DD_LOGS_CONFIG_USE_COMPRESSION` independently of the primary.
    #[tokio::test]
    async fn test_opw_primary_additional_endpoint_compresses_when_enabled() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut primary = mockito::Server::new_async().await;
        let mut extra = mockito::Server::new_async().await;

        // OPW primary must NOT have Content-Encoding
        let _primary_mock = primary
            .mock("POST", "/logs")
            .match_header("Content-Encoding", Matcher::Missing)
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        // Additional Datadog endpoint MUST receive Content-Encoding: zstd
        let extra_mock = extra
            .mock("POST", "/extra")
            .match_header("Content-Encoding", "zstd")
            .with_status(202)
            .expect(1)
            .create_async()
            .await;

        let config = LogFlusherConfig {
            api_key: "key".to_string(),
            site: "datadoghq.com".to_string(),
            mode: Destination::ObservabilityPipelinesWorker {
                url: format!("{}/logs", primary.url()),
            },
            additional_endpoints: vec![LogsAdditionalEndpoint {
                api_key: "extra-key".to_string(),
                url: format!("{}/extra", extra.url()),
                is_reliable: true,
            }],
            use_compression: true,
            compression_level: 3,
            flush_timeout: Duration::from_secs(5),
            format: crate::config::IntakeFormat::default(),
        };

        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());
        handle
            .insert_batch(vec![make_entry("compressed extra")])
            .expect("insert");

        assert!(flusher.flush(vec![]).await.is_empty());
        extra_mock.assert_async().await;
    }

    /// Even when `use_compression: true`, the OPW primary endpoint must never
    /// receive a `Content-Encoding` header — OPW does not support zstd.
    #[tokio::test]
    async fn test_opw_primary_never_compressed_even_when_flag_set() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut mock_server = mockito::Server::new_async().await;
        let mock = mock_server
            .mock("POST", "/logs")
            .match_header("Content-Encoding", Matcher::Missing)
            .with_status(200)
            .expect(1)
            .create_async()
            .await;

        let config = LogFlusherConfig {
            api_key: "key".to_string(),
            site: "datadoghq.com".to_string(),
            mode: Destination::ObservabilityPipelinesWorker {
                url: format!("{}/logs", mock_server.url()),
            },
            additional_endpoints: vec![],
            use_compression: true, // flag set but must not reach OPW
            compression_level: 3,
            flush_timeout: Duration::from_secs(5),
            format: crate::config::IntakeFormat::default(),
        };

        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());
        handle
            .insert_batch(vec![make_entry("opw no compress")])
            .expect("insert");

        assert!(flusher.flush(vec![]).await.is_empty());
        mock.assert_async().await;
    }

    /// Additional-endpoint failures are best-effort: their builders are NOT
    /// included in the returned retry vec, even when they exhaust all retries.
    /// Only primary-endpoint failures are tracked for cross-invocation retry.
    #[tokio::test]
    async fn test_additional_endpoint_failures_not_tracked_for_retry() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut primary = mockito::Server::new_async().await;
        let mut extra = mockito::Server::new_async().await;

        let _primary_mock = primary
            .mock("POST", "/api/v2/logs")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;
        // Additional endpoint always returns 503 — exhausts per-invocation retries.
        let _extra_mock = extra
            .mock("POST", "/extra")
            .with_status(503)
            .expect(3) // MAX_FLUSH_ATTEMPTS
            .create_async()
            .await;

        let config = LogFlusherConfig {
            api_key: "key".to_string(),
            site: "datadoghq.com".to_string(),
            mode: Destination::ObservabilityPipelinesWorker {
                url: format!("{}/api/v2/logs", primary.url()),
            },
            additional_endpoints: vec![LogsAdditionalEndpoint {
                api_key: "extra-key".to_string(),
                url: format!("{}/extra", extra.url()),
                is_reliable: true,
            }],
            use_compression: false,
            compression_level: 3,
            flush_timeout: Duration::from_secs(5),
            format: crate::config::IntakeFormat::default(),
        };

        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());
        handle
            .insert_batch(vec![make_entry("test")])
            .expect("insert");

        let result = flusher.flush(vec![]).await;
        assert!(
            result.is_empty(),
            "additional-endpoint failures are best-effort and must not be tracked for retry"
        );
    }

    /// A custom format: gzip, no `DD-PROTOCOL`, extra headers and the timestamp headers, on
    /// the primary and the additional endpoints alike.
    #[tokio::test]
    async fn test_custom_format_gzip_and_headers() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());

        let mut primary = mockito::Server::new_async().await;
        let mut extra = mockito::Server::new_async().await;
        let expect = |server: &mut mockito::Server, key: &'static str| {
            server
                .mock("POST", "/api/v2/logs")
                .match_header("DD-API-KEY", key)
                .match_header("DD-EVP-ORIGIN", "serverless")
                .match_header("DD-PROTOCOL", Matcher::Missing)
                .match_header("Content-Encoding", "gzip")
                .match_header("dd-message-timestamp", "1700000000000")
                .match_header("dd-current-timestamp", Matcher::Regex(r"^\d{13}$".into()))
                .with_status(202)
                .expect(1)
                .create()
        };
        let primary_mock = expect(&mut primary, "test-api-key");
        let extra_mock = expect(&mut extra, "extra-key");

        let config = LogFlusherConfig {
            mode: Destination::DatadogUrl {
                url: format!("{}/api/v2/logs", primary.url()),
            },
            additional_endpoints: vec![LogsAdditionalEndpoint {
                api_key: "extra-key".to_string(),
                url: format!("{}/api/v2/logs", extra.url()),
                is_reliable: true,
            }],
            use_compression: true,
            compression_level: 6,
            format: crate::config::IntakeFormat {
                compression_kind: CompressionKind::Gzip,
                protocol: None,
                headers: vec![("DD-EVP-ORIGIN".to_string(), "serverless".to_string())],
                identity_encoding: true,
                timestamp_headers: true,
            },
            ..config_for_mock(&primary.url())
        };
        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());
        handle
            .insert_batch(vec![make_entry("a"), make_entry("b")])
            .expect("insert");
        assert!(flusher.flush(vec![]).await.is_empty());
        primary_mock.assert_async().await;
        extra_mock.assert_async().await;
    }

    /// Uncompressed batches say `Content-Encoding: identity` when asked to.
    #[tokio::test]
    async fn test_identity_encoding_when_uncompressed() {
        let (service, handle) = AggregatorService::new();
        let _task = tokio::spawn(service.run());
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/api/v2/logs")
            .match_header("Content-Encoding", "identity")
            .with_status(202)
            .expect(1)
            .create_async()
            .await;
        let mut config = config_for_mock(&server.url());
        config.format.identity_encoding = true;
        let client = reqwest::Client::builder().build().expect("client");
        let flusher = LogFlusher::new(config, client, handle.clone());
        handle.insert_batch(vec![make_entry("a")]).expect("insert");
        assert!(flusher.flush(vec![]).await.is_empty());
        mock.assert_async().await;
    }

    #[test]
    fn test_gzip_round_trip_and_level_clamp() {
        use std::io::Read as _;
        for level in [-5, 1, 6, 42] {
            let gz = compress_gzip(b"[{\"message\":\"x\"}]", level).expect("gzip");
            let mut out = String::new();
            flate2::read::GzDecoder::new(gz.as_slice())
                .read_to_string(&mut out)
                .expect("gunzip");
            assert_eq!(out, "[{\"message\":\"x\"}]");
        }
    }

    #[test]
    fn test_last_timestamp() {
        let cases: [(&[u8], i64); 4] = [
            (b"[]", 0),
            (br#"[{"message":"a","timestamp":1}]"#, 1),
            (
                br#"[{"timestamp":1,"message":"x"},{"message":"\"timestamp\":9","timestamp":2}]"#,
                2,
            ),
            (br#"[{"timestamp":3,"message":"\"timestamp\":9"}]"#, 3),
        ];
        for (batch, want) in cases {
            assert_eq!(
                last_timestamp(batch),
                want,
                "{}",
                String::from_utf8_lossy(batch)
            );
        }
    }
}
