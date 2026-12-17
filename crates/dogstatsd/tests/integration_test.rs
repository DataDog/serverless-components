// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0
#![allow(clippy::disallowed_methods)]

use dogstatsd::metric::SortedTags;
use dogstatsd::{
    aggregator::Aggregator as MetricsAggregator,
    aggregator::{AggregatorHandle, AggregatorService},
    api_key::ApiKeyFactory,
    constants::CONTEXTS,
    datadog::{DdDdUrl, MetricsIntakeUrlPrefix, MetricsIntakeUrlPrefixOverride, SeriesFormat},
    dogstatsd::{DogStatsD, DogStatsDConfig},
    flusher::{Flusher, FlusherConfig},
};
use mockito::Server;
use std::sync::Arc;
use tokio::{
    net::UdpSocket,
    time::{Duration, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use zstd::zstd_safe::CompressionLevel;

#[cfg(all(windows, feature = "windows-pipes"))]
use tokio::{
    io::AsyncWriteExt,
    net::windows::named_pipe::{ClientOptions, NamedPipeClient},
    time::Instant,
};

#[cfg(test)]
#[tokio::test]
async fn dogstatsd_server_ships_series() {
    use dogstatsd::datadog::RetryStrategy;

    let mut mock_server = Server::new_async().await;

    let mock = mock_server
        .mock("POST", "/api/v2/series")
        .match_header("DD-API-KEY", "mock-api-key")
        .match_header("Content-Type", "application/json")
        .with_status(202)
        .create_async()
        .await;

    // Create the aggregator service
    let (service, handle) =
        AggregatorService::new(SortedTags::parse("sometkey:somevalue").unwrap(), CONTEXTS)
            .expect("failed to create aggregator service");

    // Start the service in a background task
    tokio::spawn(service.run());

    let _ = start_dogstatsd(handle.clone()).await;

    let api_key_factory = ApiKeyFactory::new("mock-api-key");

    let metrics_flusher = Flusher::new(FlusherConfig {
        api_key_factory: Arc::new(api_key_factory),
        aggregator_handle: handle.clone(),
        metrics_intake_url_prefix: MetricsIntakeUrlPrefix::new(
            None,
            MetricsIntakeUrlPrefixOverride::maybe_new(
                None,
                Some(DdDdUrl::new(mock_server.url()).expect("failed to create URL")),
            ),
        )
        .expect("failed to create URL"),
        client: reqwest::Client::builder()
            .build()
            .expect("failed to build client"),
        retry_strategy: RetryStrategy::Immediate(3),
        compression_level: Some(
            CompressionLevel::try_from(6).expect("failed to create compression level"),
        ),
        series_format: SeriesFormat::Json,
    });

    let server_address = "127.0.0.1:18125";
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .expect("unable to bind UDP socket");
    let metric = "custom_metric:1|g";

    socket
        .send_to(metric.as_bytes(), &server_address)
        .await
        .expect("unable to send metric");

    let flush = async {
        while !mock.matched() {
            sleep(Duration::from_millis(100)).await;
            metrics_flusher.flush().await;
        }
    };

    let result = timeout(Duration::from_millis(1000), flush).await;

    match result {
        Ok(_) => mock.assert(),
        Err(_) => panic!("timed out before server received metric flush"),
    }
}

async fn start_dogstatsd(aggregator_handle: AggregatorHandle) -> CancellationToken {
    start_dogstatsd_on_port(aggregator_handle, 18125, None).await
}

async fn start_dogstatsd_on_port(
    aggregator_handle: AggregatorHandle,
    port: u16,
    buffer_size: Option<usize>,
) -> CancellationToken {
    let dogstatsd_config = DogStatsDConfig {
        host: "127.0.0.1".to_string(),
        port,
        metric_namespace: None,
        #[cfg(all(windows, feature = "windows-pipes"))]
        windows_pipe_name: None,
        so_rcvbuf: None,
        buffer_size,
        queue_size: None,
        histograms_and_sets: false,
        drop_host_tag: false,
        metric_names: None,
    };
    let dogstatsd_cancel_token = tokio_util::sync::CancellationToken::new();
    let dogstatsd_client = DogStatsD::new(
        &dogstatsd_config,
        aggregator_handle,
        dogstatsd_cancel_token.clone(),
    )
    .await;

    tokio::spawn(async move {
        dogstatsd_client.spin().await;
    });

    dogstatsd_cancel_token
}

#[cfg(test)]
#[tokio::test]
async fn test_send_with_retry_immediate_failure() {
    use dogstatsd::datadog::{DdApi, DdDdUrl, RetryStrategy};
    use dogstatsd::metric::{SortedTags, parse};

    let mut server = Server::new_async().await;
    let mock = server
        .mock("POST", "/api/v2/series")
        .with_status(500)
        .with_body("Internal Server Error")
        .expect(3)
        .create_async()
        .await;

    let retry_strategy = RetryStrategy::Immediate(3);
    let dd_api = DdApi::new(
        "test_key".to_string(),
        MetricsIntakeUrlPrefix::new(
            None,
            MetricsIntakeUrlPrefixOverride::maybe_new(
                None,
                Some(DdDdUrl::new(server.url()).expect("failed to create URL")),
            ),
        )
        .expect("failed to create URL"),
        reqwest::Client::builder()
            .build()
            .expect("failed to build client"),
        retry_strategy.clone(),
        Some(6),
        SeriesFormat::Json,
    );

    // Create a series using the Aggregator
    let mut aggregator = MetricsAggregator::new(SortedTags::parse("test:value").unwrap(), 1)
        .expect("failed to create aggregator");
    let metric = parse("test:1|c").expect("failed to parse metric");
    aggregator.insert(metric).expect("failed to insert metric");
    let series = aggregator.to_series();

    let result = dd_api.ship_series(&series).await;

    // The result should be an error since we got a 500 response
    assert!(result.is_err());

    // Verify that the mock was called exactly 3 times
    mock.assert_async().await;
}

#[cfg(test)]
#[tokio::test]
async fn test_send_with_retry_linear_backoff_success() {
    use dogstatsd::datadog::{DdApi, DdDdUrl, RetryStrategy};
    use dogstatsd::metric::{SortedTags, parse};

    let mut server = Server::new_async().await;
    let mock = server
        .mock("POST", "/api/v2/series")
        .with_status(500)
        .with_body("Internal Server Error")
        .expect(1)
        .create_async()
        .await;

    let success_mock = server
        .mock("POST", "/api/v2/series")
        .with_status(200)
        .with_body("Success")
        .expect(1)
        .create_async()
        .await;

    let retry_strategy = RetryStrategy::LinearBackoff(3, 1); // 3 attempts, 1ms delay
    let dd_api = DdApi::new(
        "test_key".to_string(),
        MetricsIntakeUrlPrefix::new(
            None,
            MetricsIntakeUrlPrefixOverride::maybe_new(
                None,
                Some(DdDdUrl::new(server.url()).expect("failed to create URL")),
            ),
        )
        .expect("failed to create URL"),
        reqwest::Client::builder()
            .build()
            .expect("failed to build client"),
        retry_strategy.clone(),
        Some(6),
        SeriesFormat::Json,
    );

    // Create a series using the Aggregator
    let mut aggregator = MetricsAggregator::new(SortedTags::parse("test:value").unwrap(), 1)
        .expect("failed to create aggregator");
    let metric = parse("test:1|c").expect("failed to parse metric");
    aggregator.insert(metric).expect("failed to insert metric");
    let series = aggregator.to_series();

    let result = dd_api.ship_series(&series).await;

    // The result should be Ok since we got a 200 response on retry
    assert!(result.is_ok());
    if let Ok(response) = result {
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    } else {
        panic!("Expected Ok result");
    }

    // Verify that both mocks were called exactly once
    mock.assert_async().await;
    success_mock.assert_async().await;
}

#[cfg(test)]
#[tokio::test]
async fn test_send_with_retry_immediate_failure_after_one_attempt() {
    use dogstatsd::datadog::{DdApi, DdDdUrl, RetryStrategy};
    use dogstatsd::flusher::ShippingError;
    use dogstatsd::metric::{SortedTags, parse};

    let mut server = Server::new_async().await;
    let mock = server
        .mock("POST", "/api/v2/series")
        .with_status(500)
        .with_body("Internal Server Error")
        .expect(1)
        .create_async()
        .await;

    let retry_strategy = RetryStrategy::Immediate(1); // Only 1 attempt
    let dd_api = DdApi::new(
        "test_key".to_string(),
        MetricsIntakeUrlPrefix::new(
            None,
            MetricsIntakeUrlPrefixOverride::maybe_new(
                None,
                Some(DdDdUrl::new(server.url()).expect("failed to create URL")),
            ),
        )
        .expect("failed to create URL"),
        reqwest::Client::builder()
            .build()
            .expect("failed to build client"),
        retry_strategy.clone(),
        Some(6),
        SeriesFormat::Json,
    );

    // Create a series using the Aggregator
    let mut aggregator = MetricsAggregator::new(SortedTags::parse("test:value").unwrap(), 1)
        .expect("failed to create aggregator");
    let metric = parse("test:1|c").expect("failed to parse metric");
    aggregator.insert(metric).expect("failed to insert metric");
    let series = aggregator.to_series();

    let result = dd_api.ship_series(&series).await;

    // The result should be an error since we got a 500 response
    assert!(result.is_err());
    if let Err(ShippingError::Destination(Some(status), msg)) = result {
        assert_eq!(status, reqwest::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(msg, "Failed to send request after 1 attempts");
    } else {
        panic!("Expected ShippingError::Destination with status 500");
    }

    // Verify that the mock was called exactly once
    mock.assert_async().await;
}

/// Verifies that `spin()` exits promptly when cancelled on a quiet socket
/// (no packets arriving). Without cancellation-aware awaiting in the reader,
/// the task would block on `recv_from` indefinitely.
#[cfg(test)]
#[tokio::test]
async fn test_spin_exits_on_cancellation_without_traffic() {
    use dogstatsd::metric::SortedTags;

    let (service, handle) =
        AggregatorService::new(SortedTags::parse("test:value").unwrap(), CONTEXTS)
            .expect("aggregator service creation failed");
    tokio::spawn(service.run());

    let cancel_token = CancellationToken::new();
    let dogstatsd = DogStatsD::new(
        &DogStatsDConfig {
            host: "127.0.0.1".to_string(),
            port: 18128,
            metric_namespace: None,
            #[cfg(all(windows, feature = "windows-pipes"))]
            windows_pipe_name: None,
            so_rcvbuf: None,
            buffer_size: None,
            queue_size: None,
            histograms_and_sets: false,
            drop_host_tag: false,
            metric_names: None,
        },
        handle.clone(),
        cancel_token.clone(),
    )
    .await;

    let spin_handle = tokio::spawn(async move {
        dogstatsd.spin().await;
    });

    // Cancel immediately — no packets sent
    cancel_token.cancel();

    // spin() must exit within 500ms; if it blocks on recv_from this times out.
    let result = timeout(Duration::from_millis(500), spin_handle).await;
    assert!(
        result.is_ok(),
        "spin() should exit promptly after cancellation on a quiet socket"
    );

    handle.shutdown().expect("shutdown failed");
}

/// Verifies that when the internal queue is full, the server drops packets
/// rather than blocking, and still delivers the metrics it did accept.
/// Uses queue_size=1 so the queue saturates almost immediately.
#[cfg(test)]
#[tokio::test]
async fn test_queue_full_drops_packets_without_blocking() {
    use dogstatsd::metric::SortedTags;

    let (service, handle) =
        AggregatorService::new(SortedTags::parse("test:value").unwrap(), CONTEXTS)
            .expect("aggregator service creation failed");
    tokio::spawn(service.run());

    let cancel_token = CancellationToken::new();
    let dogstatsd = DogStatsD::new(
        &DogStatsDConfig {
            host: "127.0.0.1".to_string(),
            port: 18129,
            metric_namespace: None,
            #[cfg(all(windows, feature = "windows-pipes"))]
            windows_pipe_name: None,
            so_rcvbuf: None,
            buffer_size: None,
            queue_size: Some(1),
            histograms_and_sets: false,
            drop_host_tag: false,
            metric_names: None,
        },
        handle.clone(),
        cancel_token.clone(),
    )
    .await;

    let spin_handle = tokio::spawn(async move {
        dogstatsd.spin().await;
    });

    sleep(Duration::from_millis(50)).await;

    // Fire 200 packets as fast as possible — with queue_size=1, most will be dropped.
    let socket = UdpSocket::bind("0.0.0.0:0").await.expect("bind failed");
    for i in 0..200 {
        let msg = format!("qfull.m{}:{}|c\n", i, i);
        let _ = socket.send_to(msg.as_bytes(), "127.0.0.1:18129").await;
    }

    // Give the processor time to consume what it received.
    sleep(Duration::from_millis(300)).await;

    let response = handle.flush().await.expect("flush failed");
    let received: usize = response.series.iter().map(|s| s.len()).sum();

    // With queue_size=1, we expect some metrics to arrive but not all 200.
    // The exact number depends on timing, so just verify:
    // 1. At least some metrics got through (server isn't broken)
    // 2. Fewer than all 200 arrived (drops happened)
    assert!(
        received > 0,
        "expected at least some metrics to arrive, got 0"
    );
    assert!(
        received < 200,
        "expected some packets to be dropped with queue_size=1, but all {} arrived",
        received
    );

    cancel_token.cancel();
    let _ = timeout(Duration::from_millis(500), spin_handle).await;
    handle.shutdown().expect("shutdown failed");
}

/// Verifies that `buffer_size` actually controls how many bytes the server
/// reads per UDP packet. Sends a payload larger than a small buffer and
/// checks that metrics are lost, then sends the same payload to a server
/// with a large enough buffer and checks that all metrics arrive.
#[cfg(test)]
#[tokio::test]
async fn test_buffer_size_limits_udp_read() {
    use dogstatsd::metric::SortedTags;

    // Build a payload of ~40 metrics, each ~30 bytes → ~1200 bytes total.
    // With buffer_size=256 the server will truncate the packet and lose most
    // metrics. With buffer_size=8192 everything fits.
    let metrics: Vec<String> = (0..40)
        .map(|i| format!("buf.test.m{}:{}|c", i, i))
        .collect();
    let payload = metrics.join("\n") + "\n";
    assert!(
        payload.len() > 256,
        "payload must exceed the small buffer size"
    );

    // --- Small buffer: expect truncation ---
    let (service_small, handle_small) =
        AggregatorService::new(SortedTags::parse("test:value").unwrap(), CONTEXTS)
            .expect("aggregator service creation failed");
    tokio::spawn(service_small.run());

    let cancel_small = start_dogstatsd_on_port(handle_small.clone(), 18126, Some(256)).await;
    sleep(Duration::from_millis(50)).await;

    let socket = UdpSocket::bind("0.0.0.0:0").await.expect("unable to bind");
    socket
        .send_to(payload.as_bytes(), "127.0.0.1:18126")
        .await
        .expect("send failed");
    sleep(Duration::from_millis(100)).await;

    let resp_small = handle_small.flush().await.expect("flush failed");
    let small_count: usize = resp_small.series.iter().map(|s| s.len()).sum();

    cancel_small.cancel();
    handle_small.shutdown().expect("shutdown failed");

    // --- Large buffer: expect all metrics ---
    let (service_large, handle_large) =
        AggregatorService::new(SortedTags::parse("test:value").unwrap(), CONTEXTS)
            .expect("aggregator service creation failed");
    tokio::spawn(service_large.run());

    let cancel_large = start_dogstatsd_on_port(handle_large.clone(), 18127, Some(8192)).await;
    sleep(Duration::from_millis(50)).await;

    let socket2 = UdpSocket::bind("0.0.0.0:0").await.expect("unable to bind");
    socket2
        .send_to(payload.as_bytes(), "127.0.0.1:18127")
        .await
        .expect("send failed");
    sleep(Duration::from_millis(100)).await;

    let resp_large = handle_large.flush().await.expect("flush failed");
    let large_count: usize = resp_large.series.iter().map(|s| s.len()).sum();

    cancel_large.cancel();
    handle_large.shutdown().expect("shutdown failed");

    // The small buffer must have fewer metrics than the large buffer
    assert!(
        small_count < large_count,
        "small buffer ({} metrics) should receive fewer metrics than large buffer ({} metrics)",
        small_count,
        large_count
    );
    assert_eq!(
        large_count, 40,
        "large buffer should receive all 40 metrics"
    );
}

#[cfg(test)]
#[cfg(all(windows, feature = "windows-pipes"))]
#[tokio::test]
async fn test_named_pipe_basic_communication() {
    let pipe_name = r"\\.\pipe\test_dogstatsd_basic";
    let (service, handle) = AggregatorService::new(SortedTags::parse("test:value").unwrap(), 1_024)
        .expect("aggregator service creation failed");
    tokio::spawn(service.run());

    let cancel_token = CancellationToken::new();

    // Start DogStatsD server
    let dogstatsd_task = {
        let handle = handle.clone();
        let cancel_token = cancel_token.clone();
        tokio::spawn(async move {
            let dogstatsd = DogStatsD::new(
                &DogStatsDConfig {
                    host: String::new(),
                    port: 0,
                    metric_namespace: None,
                    windows_pipe_name: Some(pipe_name.to_string()),
                    so_rcvbuf: None,
                    buffer_size: None,
                    queue_size: None,
                    histograms_and_sets: false,
                    drop_host_tag: false,
                    metric_names: None,
                },
                handle,
                cancel_token,
            )
            .await;
            dogstatsd.spin().await;
        })
    };

    sleep(Duration::from_millis(100)).await;

    // Connect client and send metric
    let mut client = ClientOptions::new().open(pipe_name).expect("client open");
    client
        .write_all(b"test.metric:42|c\n")
        .await
        .expect("write failed");
    client.flush().await.expect("flush failed");

    sleep(Duration::from_millis(100)).await;

    // Verify metric was received
    let response = handle.flush().await.expect("flush failed");
    assert_eq!(response.series.len(), 1);

    // Cleanup
    cancel_token.cancel();
    let result = timeout(Duration::from_millis(500), dogstatsd_task).await;
    assert!(result.is_ok(), "task should complete after cancellation");
    handle.shutdown().expect("shutdown failed");
}

/// Starts DogStatsD with a named pipe and, for a non-zero `udp_port`, UDP beside it. UDP is
/// bound when this returns; the pipe server starts in `spin`, so open it with
/// `open_pipe_client`.
#[cfg(all(windows, feature = "windows-pipes"))]
async fn start_dogstatsd_with_pipe(
    handle: AggregatorHandle,
    pipe_name: &str,
    udp_port: u16,
    so_rcvbuf: Option<usize>,
) -> (tokio::task::JoinHandle<()>, CancellationToken) {
    let cancel_token = CancellationToken::new();
    let dogstatsd = DogStatsD::new(
        &DogStatsDConfig {
            host: "127.0.0.1".to_string(),
            port: udp_port,
            metric_namespace: None,
            windows_pipe_name: Some(pipe_name.to_string()),
            so_rcvbuf,
            buffer_size: None,
            queue_size: None,
            histograms_and_sets: false,
            drop_host_tag: false,
            metric_names: None,
        },
        handle,
        cancel_token.clone(),
    )
    .await;
    (tokio::spawn(dogstatsd.spin()), cancel_token)
}

/// Opens a client on `pipe_name`, retrying until the pipe server has created it.
#[cfg(all(windows, feature = "windows-pipes"))]
async fn open_pipe_client(pipe_name: &str) -> NamedPipeClient {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match ClientOptions::new().open(pipe_name) {
            Ok(client) => return client,
            Err(_) if Instant::now() < deadline => sleep(Duration::from_millis(10)).await,
            Err(e) => panic!("could not open pipe {pipe_name}: {e}"),
        }
    }
}

/// Flushes until every name in `names` has appeared in the flushed series. Panics if DogStatsD
/// stops first, or after a deadline.
#[cfg(all(windows, feature = "windows-pipes"))]
async fn flush_until_seen(
    handle: &AggregatorHandle,
    dogstatsd_task: &tokio::task::JoinHandle<()>,
    names: &[&str],
) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut flushed = String::new();
    while !names.iter().all(|name| flushed.contains(name)) {
        assert!(
            !dogstatsd_task.is_finished(),
            "DogStatsD stopped while waiting for {names:?}"
        );
        assert!(
            Instant::now() < deadline,
            "metrics {names:?} were not received; flushed: {flushed}"
        );
        let response = handle.flush().await.expect("flush failed");
        flushed.push_str(&serde_json::to_string(&response.series).expect("serialize series"));
        sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(test)]
#[cfg(all(windows, feature = "windows-pipes"))]
#[tokio::test]
async fn test_named_pipe_and_udp_dual_listen() {
    let pipe_name = r"\\.\pipe\test_dogstatsd_dual_listen";
    let (service, handle) = AggregatorService::new(SortedTags::parse("test:value").unwrap(), 1_024)
        .expect("aggregator service creation failed");
    tokio::spawn(service.run());
    let (dogstatsd_task, cancel_token) =
        start_dogstatsd_with_pipe(handle.clone(), pipe_name, 18130, None).await;

    // One metric per transport, distinguishable by metric name.
    let socket = UdpSocket::bind("0.0.0.0:0").await.expect("bind failed");
    socket
        .send_to(b"dual.udp.metric:1|c", ("127.0.0.1", 18130))
        .await
        .expect("UDP send failed");
    let mut client = open_pipe_client(pipe_name).await;
    client
        .write_all(b"dual.pipe.metric:1|c\n")
        .await
        .expect("pipe write failed");
    client.flush().await.expect("pipe flush failed");

    flush_until_seen(
        &handle,
        &dogstatsd_task,
        &["dual.udp.metric", "dual.pipe.metric"],
    )
    .await;

    cancel_token.cancel();
    let result = timeout(Duration::from_millis(500), dogstatsd_task).await;
    assert!(result.is_ok(), "task should complete after cancellation");
    handle.shutdown().expect("shutdown failed");
}

#[cfg(test)]
#[cfg(all(windows, feature = "windows-pipes"))]
#[tokio::test]
async fn test_pipe_buffers_are_not_reused_for_udp_reads() {
    let pipe_name = r"\\.\pipe\test_dogstatsd_pipe_buffers";
    let (service, handle) = AggregatorService::new(SortedTags::parse("test:value").unwrap(), 1_024)
        .expect("aggregator service creation failed");
    tokio::spawn(service.run());
    let (dogstatsd_task, cancel_token) =
        start_dogstatsd_with_pipe(handle.clone(), pipe_name, 18132, None).await;

    // A pipe message's buffer is sized to the message. Once it is processed, it must not go
    // back to the pool that UDP reads draw from.
    let mut client = open_pipe_client(pipe_name).await;
    client
        .write_all(b"short.pipe:1|c\n")
        .await
        .expect("pipe write failed");
    client.flush().await.expect("pipe flush failed");
    flush_until_seen(&handle, &dogstatsd_task, &["short.pipe"]).await;

    // Several UDP packets longer than the pipe message, because the reader takes a pooled
    // buffer before each read. A reused pipe buffer would lose one of them.
    let socket = UdpSocket::bind("0.0.0.0:0").await.expect("bind failed");
    let names: Vec<String> = (0..4)
        .map(|i| format!("udp.after.pipe.{i}.metric.with.a.much.longer.name"))
        .collect();
    for name in &names {
        socket
            .send_to(format!("{name}:1|c").as_bytes(), ("127.0.0.1", 18132))
            .await
            .expect("UDP send failed");
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    flush_until_seen(&handle, &dogstatsd_task, &names).await;

    cancel_token.cancel();
    let result = timeout(Duration::from_millis(500), dogstatsd_task).await;
    assert!(result.is_ok(), "task should complete after cancellation");
    handle.shutdown().expect("shutdown failed");
}

#[cfg(test)]
#[cfg(all(windows, feature = "windows-pipes"))]
#[tokio::test]
async fn test_oversized_udp_datagram_keeps_both_transports_running() {
    let pipe_name = r"\\.\pipe\test_dogstatsd_oversized_udp";
    let (service, handle) = AggregatorService::new(SortedTags::parse("test:value").unwrap(), 1_024)
        .expect("aggregator service creation failed");
    tokio::spawn(service.run());
    // Room for the oversized datagram, so Windows delivers it to recvfrom instead of dropping
    // it in the kernel.
    let (dogstatsd_task, cancel_token) =
        start_dogstatsd_with_pipe(handle.clone(), pipe_name, 18131, Some(262_144)).await;

    // Larger than the default 8192-byte read buffer. Windows reports this datagram as
    // WSAEMSGSIZE, which must drop only this datagram. If it stopped DogStatsD instead, the
    // next wait fails with "DogStatsD stopped".
    let socket = UdpSocket::bind("0.0.0.0:0").await.expect("bind failed");
    let oversized = format!("oversized.metric:1|c|#tag:{}", "x".repeat(9_000));
    for datagram in [oversized.as_bytes(), b"after.oversized.udp.metric:1|c"] {
        socket
            .send_to(datagram, ("127.0.0.1", 18131))
            .await
            .expect("UDP send failed");
    }
    flush_until_seen(&handle, &dogstatsd_task, &["after.oversized.udp.metric"]).await;

    let mut client = open_pipe_client(pipe_name).await;
    client
        .write_all(b"after.oversized.pipe.metric:1|c\n")
        .await
        .expect("pipe write failed");
    client.flush().await.expect("pipe flush failed");
    flush_until_seen(&handle, &dogstatsd_task, &["after.oversized.pipe.metric"]).await;

    cancel_token.cancel();
    let result = timeout(Duration::from_millis(500), dogstatsd_task).await;
    assert!(result.is_ok(), "task should complete after cancellation");
    handle.shutdown().expect("shutdown failed");
}

#[cfg(test)]
#[cfg(all(windows, feature = "windows-pipes"))]
#[tokio::test]
async fn test_named_pipe_disconnect_reconnect() {
    let pipe_name = r"\\.\pipe\test_dogstatsd_reconnect";
    let (service, handle) = AggregatorService::new(SortedTags::parse("test:value").unwrap(), 1_024)
        .expect("aggregator service creation failed");
    tokio::spawn(service.run());

    let cancel_token = CancellationToken::new();

    // Start DogStatsD server
    let dogstatsd_task = {
        let handle = handle.clone();
        let cancel_token_clone = cancel_token.clone();
        tokio::spawn(async move {
            let dogstatsd = DogStatsD::new(
                &DogStatsDConfig {
                    host: String::new(),
                    port: 0,
                    metric_namespace: None,
                    windows_pipe_name: Some(pipe_name.to_string()),
                    so_rcvbuf: None,
                    buffer_size: None,
                    queue_size: None,
                    histograms_and_sets: false,
                    drop_host_tag: false,
                    metric_names: None,
                },
                handle,
                cancel_token_clone,
            )
            .await;
            dogstatsd.spin().await;
        })
    };

    sleep(Duration::from_millis(100)).await;

    // First client - connect, send, disconnect
    {
        let mut client1 = ClientOptions::new().open(pipe_name).expect("client1 open");
        client1
            .write_all(b"test.metric:1|c\n")
            .await
            .expect("write1");
        client1.flush().await.expect("flush1");
    } // client1 drops here (disconnect)

    sleep(Duration::from_millis(100)).await;

    // Second client - connect and send (creates new pipe each time)
    let mut client2 = ClientOptions::new().open(pipe_name).expect("client2 open");
    client2
        .write_all(b"test.metric:2|c\n")
        .await
        .expect("write2");
    client2.flush().await.expect("flush2");

    sleep(Duration::from_millis(100)).await;

    // Verify both metrics received and aggregated
    let response = handle.flush().await.expect("flush failed");
    assert!(
        !response.series.is_empty(),
        "Expected at least one series with metrics"
    );

    // Cleanup
    cancel_token.cancel();
    let result = timeout(Duration::from_millis(500), dogstatsd_task).await;
    assert!(result.is_ok(), "tasks should complete after cancellation");
    handle.shutdown().expect("shutdown failed");
}

#[cfg(test)]
#[cfg(all(windows, feature = "windows-pipes"))]
#[tokio::test]
async fn test_named_pipe_cancellation() {
    let pipe_name = r"\\.\pipe\test_dogstatsd_cancel";
    let (service, handle) = AggregatorService::new(SortedTags::parse("test:value").unwrap(), 1_024)
        .expect("aggregator service creation failed");
    tokio::spawn(service.run());

    let cancel_token = CancellationToken::new();

    // Start DogStatsD server
    let dogstatsd_task = {
        let handle = handle.clone();
        let cancel_token_clone = cancel_token.clone();
        tokio::spawn(async move {
            let dogstatsd = DogStatsD::new(
                &DogStatsDConfig {
                    host: String::new(),
                    port: 0,
                    metric_namespace: None,
                    windows_pipe_name: Some(pipe_name.to_string()),
                    so_rcvbuf: None,
                    buffer_size: None,
                    queue_size: None,
                    histograms_and_sets: false,
                    drop_host_tag: false,
                    metric_names: None,
                },
                handle,
                cancel_token_clone,
            )
            .await;
            dogstatsd.spin().await;
        })
    };

    sleep(Duration::from_millis(100)).await;

    // Cancel immediately
    cancel_token.cancel();

    // Task should complete quickly
    let result = timeout(Duration::from_millis(500), dogstatsd_task).await;
    assert!(result.is_ok(), "task should complete after cancellation");

    handle.shutdown().expect("shutdown failed");
}

#[cfg(test)]
#[cfg(all(windows, feature = "windows-pipes"))]
#[tokio::test]
async fn test_buffer_split_message() {
    let pipe_name = r"\\.\pipe\test_dogstatsd_buffer_split";
    let (service, handle) = AggregatorService::new(SortedTags::parse("test:value").unwrap(), 1_024)
        .expect("aggregator service creation failed");
    tokio::spawn(service.run());

    let cancel_token = CancellationToken::new();

    // Start DogStatsD server
    let dogstatsd_task = {
        let handle = handle.clone();
        let cancel_token_clone = cancel_token.clone();
        tokio::spawn(async move {
            let dogstatsd = DogStatsD::new(
                &DogStatsDConfig {
                    host: String::new(),
                    port: 0,
                    metric_namespace: None,
                    windows_pipe_name: Some(pipe_name.to_string()),
                    so_rcvbuf: None,
                    buffer_size: None,
                    queue_size: None,
                    histograms_and_sets: false,
                    drop_host_tag: false,
                    metric_names: None,
                },
                handle,
                cancel_token_clone,
            )
            .await;
            dogstatsd.spin().await;
        })
    };

    sleep(Duration::from_millis(100)).await;

    // Connect client and send partial message (no newline)
    let mut client = ClientOptions::new().open(pipe_name).expect("client open");
    client
        .write_all(b"test.split:1|")
        .await
        .expect("write partial");
    client.flush().await.expect("flush partial");

    // Wait briefly to simulate message arriving in separate reads
    sleep(Duration::from_millis(50)).await;

    // Verify no metrics yet - buffer should be holding incomplete message
    let response = handle.flush().await.expect("flush failed");
    assert!(
        response.series.is_empty(),
        "Expected no series from incomplete message without newline"
    );

    // Send the completion of the message
    client.write_all(b"c\n").await.expect("write completion");
    client.flush().await.expect("flush completion");

    sleep(Duration::from_millis(100)).await;

    // Verify metric was received and aggregated
    let response = handle.flush().await.expect("flush failed");
    assert!(
        !response.series.is_empty(),
        "Expected at least one series with metrics from buffered split message"
    );

    // Cleanup
    cancel_token.cancel();
    let result = timeout(Duration::from_millis(500), dogstatsd_task).await;
    assert!(result.is_ok(), "tasks should complete after cancellation");
    handle.shutdown().expect("shutdown failed");
}
