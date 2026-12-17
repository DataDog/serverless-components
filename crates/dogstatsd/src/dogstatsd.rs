// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! DogStatsD server implementation for receiving and processing metrics.
//!
//! This module implements a DogStatsD-compatible server that receives metric data from multiple
//! transport mechanisms (UDP sockets, Windows named pipes), parses the metrics, applies optional
//! namespacing, and forwards them to an aggregator for batching and shipping to Datadog.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::aggregator::AggregatorHandle;
use crate::errors::ParseError;
use crate::metric::{Metric, id, parse, parse_with_histograms_and_sets};
use crate::metric_name::MetricNameRules;
use socket2::{Domain, Protocol, Socket, Type};
use tracing::{debug, error, trace, warn};

// Windows-specific imports
#[cfg(all(windows, feature = "windows-pipes"))]
use {
    std::sync::Arc, tokio::io::AsyncReadExt, tokio::net::windows::named_pipe::ServerOptions,
    tracing::info,
};

// Default buffer size for receiving DogStatsD packets (one read call).
// Used for both UDP recv_from and Windows named pipe reads.
const DEFAULT_BUFFER_SIZE: usize = 8192;

// Internal queue capacity between the socket reader and metric processor.
// At 8 KB per packet this caps user-space buffering at ~8 MB.
const DEFAULT_QUEUE_SIZE: usize = 1024;

/// Configuration for the DogStatsD server
pub struct DogStatsDConfig {
    /// Host to bind UDP socket to (e.g., "127.0.0.1")
    pub host: String,
    /// Port to bind UDP socket to (e.g., 8125).
    /// With a named pipe, port 0 turns UDP off.
    pub port: u16,
    /// Optional namespace to prepend to all metric names (e.g., "myapp")
    pub metric_namespace: Option<String>,
    /// Optional Windows named pipe name. (e.g., "\\\\.\\pipe\\my_pipe").
    #[cfg(all(windows, feature = "windows-pipes"))]
    pub windows_pipe_name: Option<String>,
    /// Optional socket receive buffer size (SO_RCVBUF) in bytes.
    /// If None, uses the OS default. Increase this to reduce packet loss under high load.
    pub so_rcvbuf: Option<usize>,
    /// Max size of a single read from any transport (UDP or named pipe), in bytes.
    /// Defaults to 8192. For UDP, the client must batch metrics into packets of
    /// this size for the increase to take effect.
    pub buffer_size: Option<usize>,
    /// Internal queue capacity between the socket reader and metric processor.
    /// Defaults to 1024. Increase if the processor can't keep up with burst traffic.
    pub queue_size: Option<usize>,
    /// Accept histograms, timings and sets (see `metric::parse_with_histograms_and_sets`)
    /// instead of dropping them.
    pub histograms_and_sets: bool,
    /// Remove `host:` tags from metrics, as the Go Agent does in serverless mode.
    pub drop_host_tag: bool,
    /// The Go Agent's namespace and filter list rules. When set, `metric_namespace` is unused.
    pub metric_names: Option<MetricNameRules>,
}

/// How received messages become metrics.
#[derive(Debug, Clone, Default)]
struct MessageRules {
    namespace: Option<String>,
    histograms_and_sets: bool,
    drop_host_tag: bool,
    metric_names: Option<MetricNameRules>,
    go: GoMessageOptions,
}

/// Opt-in Go Agent DogStatsD settings, set with `DogStatsD::with_go_options`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GoMessageOptions {
    /// `dogstatsd_eol_required` with `udp`: a UDP packet's last message is dropped unless a
    /// newline ends it.
    pub eol_required_udp: bool,
    /// `histogram_copy_to_distribution(_prefix)`: each histogram and timing sample is also
    /// sent as a distribution named with this prefix.
    pub histogram_copy_prefix: Option<String>,
}

/// Represents the source of a DogStatsD message. Varies by transport method.
#[derive(Debug, Clone)]
pub enum MessageSource {
    /// Message received from a network socket (UDP)
    Network(SocketAddr),
    /// Message received from a Windows named pipe (Arc for efficient cloning)
    #[cfg(all(windows, feature = "windows-pipes"))]
    NamedPipe(Arc<String>),
}

impl std::fmt::Display for MessageSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network(addr) => write!(f, "{}", addr),
            #[cfg(all(windows, feature = "windows-pipes"))]
            Self::NamedPipe(name) => write!(f, "{}", name),
        }
    }
}

/// A packet read from the transport, carrying a pooled buffer.
/// The actual data is `buf[..len]` — the buffer itself is returned
/// to the pool after processing so it can be reused without allocation.
struct Packet {
    buf: Vec<u8>,
    len: usize,
    source: MessageSource,
}

impl Packet {
    fn data(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Named-pipe messages and UDP messages use different buffers.
    fn is_pooled(&self) -> bool {
        match self.source {
            MessageSource::Network(_) => true,
            #[cfg(all(windows, feature = "windows-pipes"))]
            MessageSource::NamedPipe(_) => false,
        }
    }
}

// BufferReader abstracts transport methods for metric data.
enum BufferReader {
    /// UDP socket reader (cross-platform, default transport)
    UdpSocket(tokio::net::UdpSocket),

    /// Mirror reader for testing - replays a fixed buffer
    #[allow(dead_code)]
    MirrorTest(Vec<u8>, SocketAddr),
}

/// How DogStatsD receives packets.
enum Transport {
    /// One reader task for a single transport: UDP, or the test mirror.
    Reader(BufferReader),

    /// Windows named pipe, plus UDP when it bound. `udp_socket` is `None` when the port is 0
    /// or another agent on a shared host already owns it. See `spin_named_pipe`.
    #[cfg(all(windows, feature = "windows-pipes"))]
    NamedPipe {
        pipe_name: Arc<String>,
        udp_socket: Option<tokio::net::UdpSocket>,
    },
}

/// Errors about a peer, not the socket. On a Windows UDP socket, `ConnectionReset` reports an
/// ICMP Port Unreachable reply to an earlier send.
#[cfg(all(windows, feature = "windows-pipes"))]
fn is_connection_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
    )
}

/// Windows `recvfrom` errors that concern one datagram, not the socket: `WSAEMSGSIZE` (10040),
/// a datagram larger than the buffer, and `WSAENETRESET` (10052), which on a datagram socket
/// means its time to live expired. Rust maps neither to an `ErrorKind`.
#[cfg(all(windows, feature = "windows-pipes"))]
fn is_datagram_error(e: &std::io::Error) -> bool {
    const WSAEMSGSIZE: i32 = 10040;
    const WSAENETRESET: i32 = 10052;
    matches!(e.raw_os_error(), Some(WSAEMSGSIZE | WSAENETRESET))
}

impl BufferReader {
    /// Reads one packet into the provided buffer, waiting if none is available.
    /// Returns `(bytes_read, source)`. The caller owns the buffer and can
    /// pass it through a channel without copying.
    async fn read_into(&mut self, buf: &mut [u8]) -> std::io::Result<(usize, MessageSource)> {
        match self {
            BufferReader::UdpSocket(socket) => {
                let (amt, src) = socket.recv_from(buf).await?;
                Ok((amt, MessageSource::Network(src)))
            }
            BufferReader::MirrorTest(data, addr) => {
                let len = data.len().min(buf.len());
                buf[..len].copy_from_slice(&data[..len]);
                Ok((len, MessageSource::Network(*addr)))
            }
        }
    }

    /// Non-blocking read into the provided buffer. Returns `Ok(Some(...))`
    /// if a packet is immediately available, `Ok(None)` if the socket would
    /// block. Used after `read_into()` to drain all pending packets from the
    /// kernel buffer without re-entering tokio's event loop.
    fn try_read_into(&mut self, buf: &mut [u8]) -> std::io::Result<Option<(usize, MessageSource)>> {
        match self {
            BufferReader::UdpSocket(socket) => match socket.try_recv_from(buf) {
                Ok((amt, src)) => Ok(Some((amt, MessageSource::Network(src)))),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
                Err(e) => Err(e),
            },
            // Non-UDP transports don't support non-blocking reads
            _ => Ok(None),
        }
    }
}

/// DogStatsD server to receive, parse, and forward metrics.
pub struct DogStatsD {
    cancel_token: tokio_util::sync::CancellationToken,
    aggregator_handle: AggregatorHandle,
    transport: Transport,
    rules: MessageRules,
    buf_size: usize,
    queue_size: usize,
}

impl DogStatsD {
    /// Creates a new DogStatsD server instance.
    ///
    /// Binds UDP on `config.port`. With a Windows named pipe configured, also listens on the
    /// pipe; then port 0 turns UDP off and a failed bind is logged, not fatal. Without a pipe,
    /// panics if the UDP bind fails.
    /// Metrics received will be forwarded to the provided aggregator_handle.
    #[must_use]
    pub async fn new(
        config: &DogStatsDConfig,
        aggregator_handle: AggregatorHandle,
        cancel_token: tokio_util::sync::CancellationToken,
    ) -> DogStatsD {
        // Determine if we should use a named pipe or UDP/UDS
        #[cfg(all(windows, feature = "windows-pipes"))]
        let pipe_name_opt = config.windows_pipe_name.as_ref();
        #[cfg(not(all(windows, feature = "windows-pipes")))]
        let pipe_name_opt: Option<&String> = None;

        let buf_size = match config.buffer_size {
            Some(0) => {
                error!(
                    "DogStatsD buffer_size cannot be 0, falling back to default ({})",
                    DEFAULT_BUFFER_SIZE
                );
                DEFAULT_BUFFER_SIZE
            }
            Some(size) => size,
            None => DEFAULT_BUFFER_SIZE,
        };

        let addr = format!("{}:{}", config.host, config.port);

        let transport = if let Some(pipe_name_ref) = pipe_name_opt {
            // Windows named pipe transport, plus UDP for clients without named-pipe support
            #[cfg(all(windows, feature = "windows-pipes"))]
            {
                // UDP bind is best-effort when a named pipe is configured. Multiple Azure apps
                // share the same VM on certain Windows Azure plans, and only one agent can own
                // the port. The named pipe is unique per app, so a UDP bind failure is not fatal.
                let udp_socket = if config.port == 0 {
                    info!(
                        "dogstatsd: starting to listen on named pipe {}; UDP is off (port 0)",
                        pipe_name_ref
                    );
                    None
                } else {
                    match create_udp_socket(&addr, config.so_rcvbuf).await {
                        Ok(socket) => {
                            info!(
                                "dogstatsd: starting to listen on named pipe {} and UDP {}",
                                pipe_name_ref, addr
                            );
                            Some(socket)
                        }
                        Err(e) => {
                            warn!(
                                "DogStatsD could not bind UDP {}: {}. Starting to listen on named \
                                pipe {} only; metrics sent over UDP will not be received by this \
                                agent.",
                                addr, e, pipe_name_ref
                            );
                            None
                        }
                    }
                };

                // The pipe server starts in `spin`, where the processing queue exists.
                Transport::NamedPipe {
                    pipe_name: Arc::new(pipe_name_ref.clone()),
                    udp_socket,
                }
            }
            #[cfg(not(all(windows, feature = "windows-pipes")))]
            {
                let _ = pipe_name_ref; // Suppress unused variable warning
                unreachable!(
                    "Named pipes are only supported on Windows with the windows-pipes feature \
                    enabled, cannot use pipe: {}.",
                    pipe_name_ref
                );
            }
        } else {
            // UDP socket for all platforms. Without a named pipe, UDP is the only transport, so a
            // bind failure is fatal.
            // TODO (UDS socket)
            #[allow(clippy::expect_used)]
            let socket = create_udp_socket(&addr, config.so_rcvbuf)
                .await
                .expect("couldn't create UDP socket");
            Transport::Reader(BufferReader::UdpSocket(socket))
        };

        let queue_size = match config.queue_size {
            Some(0) => {
                error!(
                    "DogStatsD queue_size cannot be 0, falling back to default ({})",
                    DEFAULT_QUEUE_SIZE
                );
                DEFAULT_QUEUE_SIZE
            }
            Some(size) => size,
            None => DEFAULT_QUEUE_SIZE,
        };

        DogStatsD {
            cancel_token,
            aggregator_handle,
            transport,
            rules: MessageRules {
                namespace: config.metric_namespace.clone(),
                histograms_and_sets: config.histograms_and_sets,
                drop_host_tag: config.drop_host_tag,
                metric_names: config.metric_names.clone(),
                go: GoMessageOptions::default(),
            },
            buf_size,
            queue_size,
        }
    }

    /// Starts the DogStatsD server with a dedicated reader task.
    ///
    /// Spawns a reader task that drains the socket into a bounded channel
    /// with `queue_size` capacity, while this task processes packets from the
    /// channel.
    ///
    /// This decoupling prevents packet loss when the OS `SO_RCVBUF`
    /// is small (or capped by the OS) by moving buffering into
    /// user space.
    ///
    /// If the queue fills up, the reader drops packets rather
    /// than blocking.
    ///
    /// With a Windows named pipe, the pipe server and the UDP reader each feed the queue from
    /// their own task. See `spin_named_pipe`.
    /// Turns on opt-in Go Agent DogStatsD settings.
    #[must_use]
    pub fn with_go_options(mut self, go: GoMessageOptions) -> Self {
        self.rules.go = go;
        self
    }

    pub async fn spin(self) {
        let DogStatsD {
            cancel_token,
            aggregator_handle,
            transport,
            rules,
            buf_size,
            queue_size,
        } = self;

        let (tx, mut rx) = tokio::sync::mpsc::channel(queue_size);
        // Buffer pool: processor returns used buffers, reader reuses them.
        // Avoids a heap allocation + zero-fill per packet in steady state.
        let (pool_tx, pool_rx) = tokio::sync::mpsc::unbounded_channel();

        match transport {
            Transport::Reader(buffer_reader) => {
                let reader_pool_tx = pool_tx.clone();
                let reader_token = cancel_token.clone();
                tokio::spawn(async move {
                    read_loop(
                        buffer_reader,
                        tx,
                        reader_token,
                        buf_size,
                        queue_size,
                        pool_rx,
                        reader_pool_tx,
                    )
                    .await;
                });

                process_loop(&mut rx, &cancel_token, &aggregator_handle, &rules, pool_tx).await;
            }
            #[cfg(all(windows, feature = "windows-pipes"))]
            Transport::NamedPipe {
                pipe_name,
                udp_socket,
            } => {
                spin_named_pipe(
                    pipe_name,
                    udp_socket,
                    QueueEnds {
                        tx,
                        rx,
                        pool_tx,
                        pool_rx,
                    },
                    &cancel_token,
                    &aggregator_handle,
                    &rules,
                    buf_size,
                    queue_size,
                )
                .await;
            }
        }
    }

    /// Process a single buffer from the transport. Used by tests via `MirrorTest`.
    #[cfg(test)]
    async fn consume_statsd(&mut self) {
        let mut buf = vec![0u8; self.buf_size];
        // Only one variant exists without the Windows named pipe feature.
        #[allow(clippy::infallible_destructuring_match)]
        let reader = match &mut self.transport {
            Transport::Reader(reader) => reader,
            #[cfg(all(windows, feature = "windows-pipes"))]
            Transport::NamedPipe { .. } => panic!("consume_statsd needs a single reader"),
        };
        #[allow(clippy::expect_used)]
        let (len, src) = reader
            .read_into(&mut buf)
            .await
            .expect("didn't receive data");
        process_packet(&buf[..len], &src, &self.aggregator_handle, &self.rules);
    }
}

/// Drains the transport into the channel as fast as possible.
///
/// Buffers are drawn from a pool (or allocated on first use) and returned by
/// the processor after parsing. In steady state this means zero heap
/// allocations in the read loop — only a `recv_from` syscall + channel send.
///
/// After each async `read_into()`, calls `try_read_into()` in a tight loop to
/// drain all packets already sitting in the kernel buffer without re-entering
/// tokio's event loop.
///
/// Uses `is_cancelled()` as a fast-path check at the top of each iteration,
/// and `tokio::select!` on the async `read_into()` to ensure the reader exits
/// promptly even on a quiet socket (where `read_into` would block forever).
///
/// With a Windows named pipe, UDP is read by `udp_read_loop_beside_pipe` instead, which does
/// the same job without the drain; keep the two in step.
async fn read_loop(
    mut reader: BufferReader,
    tx: tokio::sync::mpsc::Sender<Packet>,
    cancel: tokio_util::sync::CancellationToken,
    buf_size: usize,
    queue_capacity: usize,
    mut pool_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    pool_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) {
    let mut dropped: u64 = 0;
    while !cancel.is_cancelled() {
        // Get a buffer from the pool, or allocate if the pool is empty (cold start).
        let mut buf = pool_rx.try_recv().unwrap_or_else(|_| vec![0u8; buf_size]);

        // Async wait for the first packet, but remain cancellation-aware
        // so the reader exits promptly on a quiet socket.
        let result = tokio::select! {
            r = reader.read_into(&mut buf) => r,
            _ = cancel.cancelled() => {
                let _ = pool_tx.send(buf);
                break;
            }
        };
        let (len, source) = match result {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                debug!("DogStatsD transport closed: {}", e);
                break;
            }
            Err(e) => {
                error!("DogStatsD read error: {}", e);
                let _ = pool_tx.send(buf);
                continue;
            }
        };
        if len == 0 {
            let _ = pool_tx.send(buf);
            continue;
        }
        if !try_send_packet(&tx, Packet { buf, len, source }, &mut dropped, &pool_tx) {
            break;
        }

        // Drain any packets already in the kernel buffer without going
        // through tokio's event loop — just raw non-blocking syscalls.
        loop {
            let mut buf = pool_rx.try_recv().unwrap_or_else(|_| vec![0u8; buf_size]);
            match reader.try_read_into(&mut buf) {
                Ok(Some((0, _))) => {
                    let _ = pool_tx.send(buf);
                }
                Ok(Some((len, source))) => {
                    if !try_send_packet(&tx, Packet { buf, len, source }, &mut dropped, &pool_tx) {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = pool_tx.send(buf);
                    break;
                }
                Err(e) => {
                    error!("DogStatsD read error: {}", e);
                    let _ = pool_tx.send(buf);
                    break;
                }
            }
        }
        // If the channel was closed during batch drain, exit immediately.
        if tx.is_closed() {
            break;
        }
    }
    if dropped > 0 {
        error!(
            "DogStatsD reader exiting, {} total packets dropped (queue capacity: {})",
            dropped, queue_capacity
        );
    }
}

/// Sends a packet to the channel. Returns `false` if the channel is closed
/// (caller should exit the loop). On failure, returns the buffer to the pool
/// so it can be reused.
fn try_send_packet(
    tx: &tokio::sync::mpsc::Sender<Packet>,
    packet: Packet,
    dropped: &mut u64,
    pool: &tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) -> bool {
    match tx.try_send(packet) {
        Ok(()) => true,
        Err(tokio::sync::mpsc::error::TrySendError::Full(packet)) => {
            let _ = pool.send(packet.buf);
            *dropped += 1;
            if dropped.is_power_of_two() {
                debug!("DogStatsD queue full, {} packets dropped so far", *dropped);
            }
            true
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(packet)) => {
            let _ = pool.send(packet.buf);
            false
        }
    }
}

/// Receives packets from the channel, parses them, and forwards metrics
/// to the aggregator. After processing each packet, returns a pooled buffer
/// to the pool for reuse by the reader. On cancellation, drains any remaining
/// buffered packets before exiting so no already-read data is lost.
async fn process_loop(
    rx: &mut tokio::sync::mpsc::Receiver<Packet>,
    cancel: &tokio_util::sync::CancellationToken,
    aggregator: &AggregatorHandle,
    rules: &MessageRules,
    pool: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) {
    loop {
        tokio::select! {
            packet = rx.recv() => {
                match packet {
                    Some(packet) => {
                        process_packet(packet.data(), &packet.source, aggregator, rules);
                        if packet.is_pooled() {
                            let _ = pool.send(packet.buf);
                        }
                    }
                    None => break,
                }
            }
            _ = cancel.cancelled() => {
                while let Ok(packet) = rx.try_recv() {
                    process_packet(packet.data(), &packet.source, aggregator, rules);
                    if packet.is_pooled() {
                        let _ = pool.send(packet.buf);
                    }
                }
                break;
            }
        }
    }
}

/// Decodes a raw UDP packet into metric strings and sends them to the aggregator.
fn process_packet(
    buf: &[u8],
    src: &MessageSource,
    aggregator: &AggregatorHandle,
    rules: &MessageRules,
) {
    if buf.is_empty() {
        debug!("Received empty buffer from {}, skipping", src);
        return;
    }

    trace!("Received packet: {} bytes from {}", buf.len(), src);

    let msgs = match std::str::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => {
            error!(
                "Received non-UTF-8 packet ({} bytes) from {}, dropping: {}",
                buf.len(),
                src,
                e
            );
            return;
        }
    };
    trace!("Received message: {} from {}", msgs, src);
    let mut statsd_metric_strings: Vec<&str> = msgs.split('\n').collect();
    if rules.go.eol_required_udp
        && matches!(src, MessageSource::Network(_))
        && !msgs.ends_with('\n')
    {
        statsd_metric_strings.pop();
    }
    let metric_count_in_packet = statsd_metric_strings
        .iter()
        .filter(|m| !m.is_empty())
        .count();
    trace!("Packet contains {} metric strings", metric_count_in_packet);
    insert_metrics(statsd_metric_strings.into_iter(), aggregator, rules);
}

fn prepend_namespace(namespace: &str, metric: &mut Metric) {
    let new_name = format!("{}.{}", namespace, metric.name);
    metric.name = ustr::Ustr::from(&new_name);
    metric.id = id(metric.name, &metric.tags, metric.timestamp);
}

/// Kinds of DogStatsD message that this server receives but does not support.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Dropped {
    Histogram,
    Timing,
    Set,
    ServiceCheck,
    Event,
}

impl Dropped {
    const COUNT: usize = 5;

    fn name(self) -> &'static str {
        match self {
            Dropped::Histogram => "histogram (|h)",
            Dropped::Timing => "timing (|ms)",
            Dropped::Set => "set (|s)",
            Dropped::ServiceCheck => "service check",
            Dropped::Event => "event",
        }
    }
}

/// Why a message is not sent to the aggregator.
#[derive(Debug, PartialEq)]
enum Rejected {
    Dropped(Dropped),
    Invalid(ParseError),
}

/// Parses one message, or says why it is not a metric this server sends.
fn classify(m: &str, histograms_and_sets: bool) -> Result<Metric, Rejected> {
    if m.starts_with("_sc|") {
        return Err(Rejected::Dropped(Dropped::ServiceCheck));
    }
    if m.starts_with("_e{") {
        return Err(Rejected::Dropped(Dropped::Event));
    }
    let parsed = if histograms_and_sets {
        parse_with_histograms_and_sets(m)
    } else {
        parse(m)
    };
    parsed.map_err(|e| match &e {
        ParseError::UnsupportedType(t) => match t.as_str() {
            "h" => Rejected::Dropped(Dropped::Histogram),
            "ms" => Rejected::Dropped(Dropped::Timing),
            "s" => Rejected::Dropped(Dropped::Set),
            _ => Rejected::Invalid(e),
        },
        ParseError::Raw(_) => Rejected::Invalid(e),
    })
}

/// Records which kinds of dropped message were already logged as a warning.
struct DropWarnings([AtomicBool; Dropped::COUNT]);

impl DropWarnings {
    const fn new() -> Self {
        DropWarnings([const { AtomicBool::new(false) }; Dropped::COUNT])
    }

    /// Returns true only the first time a kind is dropped.
    fn first(&self, kind: Dropped) -> bool {
        !self.0[kind as usize].swap(true, Ordering::Relaxed)
    }
}

static DROP_WARNINGS: DropWarnings = DropWarnings::new();

/// Logs a dropped message: a warning the first time its kind arrives, then at debug level,
/// because tracers send unsupported types such as timings often.
fn log_dropped(kind: Dropped, m: &str) {
    if DROP_WARNINGS.first(kind) {
        warn!(
            "Dropped a DogStatsD {kind} message. The serverless DogStatsD server in this process \
             accepts only count (|c), gauge (|g) and distribution (|d) metrics. Further {kind} \
             messages are logged at debug level. Message: {m}",
            kind = kind.name(),
        );
    } else {
        debug!(
            "Serverless DogStatsD dropped unsupported {} message: {}",
            kind.name(),
            m
        );
    }
}

/// Parses metric strings, applies optional namespace, and sends them to the aggregator.
fn insert_metrics<'a, I>(msg: I, aggregator: &AggregatorHandle, rules: &MessageRules)
where
    I: Iterator<Item = &'a str>,
{
    let all_valid_metrics: Vec<Metric> = msg
        .filter(|m| {
            !m.is_empty()
                // todo(serverless): remove this hack, and create a blocklist for metrics
                // or another mechanism for this.
                //
                // avoid metric duplication with lambda layer
                && !m.starts_with("aws.lambda.enhanced.invocations")
        })
        .map(|m| m.replace('\n', ""))
        .filter_map(|m| match classify(m.as_str(), rules.histograms_and_sets) {
            Ok(metric) => Some(metric),
            Err(Rejected::Dropped(kind)) => {
                log_dropped(kind, &m);
                None
            }
            Err(Rejected::Invalid(e)) => {
                error!("Failed to parse metric {}: {}", m, e);
                None
            }
        })
        .filter_map(|mut metric| {
            if rules.drop_host_tag
                && let Some(tags) = metric.tags.as_mut()
            {
                tags.remove_key("host");
                metric.id = id(metric.name, &metric.tags, metric.timestamp);
            }
            if let Some(names) = &rules.metric_names {
                let name = names.apply(&metric.name)?;
                metric.name = ustr::Ustr::from(&name);
                metric.id = id(metric.name, &metric.tags, metric.timestamp);
            } else if let Some(ns) = rules.namespace.as_deref() {
                prepend_namespace(ns, &mut metric);
            }
            Some(metric)
        })
        .flat_map(|metric| {
            let copy = match (&rules.go.histogram_copy_prefix, &metric.value) {
                (Some(prefix), crate::metric::MetricValue::Histogram(samples)) => {
                    let name = ustr::Ustr::from(&format!("{prefix}{}", metric.name));
                    Some(Metric {
                        name,
                        value: crate::metric::MetricValue::Distribution(
                            crate::metric::histogram_sketch(samples),
                        ),
                        tags: metric.tags.clone(),
                        id: id(name, &metric.tags, metric.timestamp),
                        timestamp: metric.timestamp,
                    })
                }
                _ => None,
            };
            std::iter::once(metric).chain(copy)
        })
        .collect();
    if !all_valid_metrics.is_empty() {
        debug!(
            "Parsed {} valid metrics, sending to aggregator",
            all_valid_metrics.len()
        );
        // Send metrics through the channel - no lock needed!
        if let Err(e) = aggregator.insert_batch(all_valid_metrics) {
            error!("Failed to send metrics to aggregator: {}", e);
        }
    }
}

async fn create_udp_socket(
    addr: &str,
    so_rcvbuf: Option<usize>,
) -> std::io::Result<tokio::net::UdpSocket> {
    // Resolve via lookup_host to support hostnames (e.g. "localhost:8125"),
    // matching the previous behavior of tokio::net::UdpSocket::bind().
    let socket_addr = tokio::net::lookup_host(addr).await?.next().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Could not resolve address '{}'", addr),
        )
    })?;

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;

    // Log the kernel's rmem_max cap so operators can tell
    // whether the requested SO_RCVBUF was capped by the OS.
    #[cfg(target_os = "linux")]
    if let Ok(rmem_max) = std::fs::read_to_string("/proc/sys/net/core/rmem_max") {
        debug!("DogStatsD Kernel rmem_max={} bytes", rmem_max.trim());
    }

    if let Some(buf_size) = so_rcvbuf {
        socket.set_recv_buffer_size(buf_size)?;

        // The kernel may cap the value; log what we actually got.
        let actual = socket.recv_buffer_size().unwrap_or(0);
        debug!(
            "DogStatsD SO_RCVBUF: requested={} bytes, actual={} bytes",
            buf_size, actual
        );
    } else {
        debug!(
            "DogStatsD using default SO_RCVBUF: {} bytes",
            socket.recv_buffer_size().unwrap_or(0)
        );
    }

    // Required for tokio compatibility
    socket.set_nonblocking(true)?;

    socket.bind(&socket_addr.into())?;

    let std_socket: std::net::UdpSocket = socket.into();
    tokio::net::UdpSocket::from_std(std_socket)
}

/// Reads UDP beside the named pipe. Same job as `read_loop`; keep the two in step. It differs
/// in two ways:
/// - No `try_recv_from` drain. The drain never yields, so on a one-core host it would starve
///   the pipe task; async `recv_from` yields under tokio's cooperative budget.
/// - It skips peer and single-datagram errors and returns any other error, which makes
///   `spin_named_pipe` stop DogStatsD.
#[cfg(all(windows, feature = "windows-pipes"))]
async fn udp_read_loop_beside_pipe(
    socket: tokio::net::UdpSocket,
    tx: tokio::sync::mpsc::Sender<Packet>,
    stop: tokio_util::sync::CancellationToken,
    buf_size: usize,
    queue_capacity: usize,
    mut pool_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    pool_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) -> std::io::Result<()> {
    let mut dropped: u64 = 0;
    let mut exit = Ok(());
    while !stop.is_cancelled() {
        // Get a buffer from the pool, or allocate if the pool is empty (cold start).
        let mut buf = pool_rx.try_recv().unwrap_or_else(|_| vec![0u8; buf_size]);

        let result = tokio::select! {
            r = socket.recv_from(&mut buf) => r,
            _ = stop.cancelled() => {
                let _ = pool_tx.send(buf);
                break;
            }
        };
        match result {
            Ok((0, _)) => {
                let _ = pool_tx.send(buf);
            }
            Ok((len, src)) => {
                let packet = Packet {
                    buf,
                    len,
                    source: MessageSource::Network(src),
                };
                if !try_send_packet(&tx, packet, &mut dropped, &pool_tx) {
                    break;
                }
            }
            Err(e) if is_connection_error(&e) => {
                debug!("DogStatsD UDP read skipped a connection error: {}", e);
                let _ = pool_tx.send(buf);
            }
            Err(e) if is_datagram_error(&e) => {
                error!("DogStatsD read error: {}", e);
                let _ = pool_tx.send(buf);
            }
            Err(e) => {
                let _ = pool_tx.send(buf);
                exit = Err(e);
                break;
            }
        }
    }
    if dropped > 0 {
        error!(
            "DogStatsD UDP reader exiting, {} total packets dropped (queue capacity: {})",
            dropped, queue_capacity
        );
    }
    exit
}

/// Both ends of the processing queue and the buffer pool, handed to `spin_named_pipe`.
#[cfg(all(windows, feature = "windows-pipes"))]
struct QueueEnds {
    tx: tokio::sync::mpsc::Sender<Packet>,
    rx: tokio::sync::mpsc::Receiver<Packet>,
    pool_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    pool_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
}

/// Runs the named pipe server and, when it bound, the UDP reader, each in its own task feeding
/// the processing queue. This follows the trace agent's TCP and named-pipe listeners: heavy UDP
/// traffic can't starve the pipe, and if either transport stops on its own, DogStatsD logs an
/// error and stops completely instead of running with one transport.
#[cfg(all(windows, feature = "windows-pipes"))]
#[allow(clippy::too_many_arguments)]
async fn spin_named_pipe(
    pipe_name: Arc<String>,
    udp_socket: Option<tokio::net::UdpSocket>,
    queue: QueueEnds,
    cancel_token: &tokio_util::sync::CancellationToken,
    aggregator: &AggregatorHandle,
    rules: &MessageRules,
    buf_size: usize,
    queue_size: usize,
) {
    let QueueEnds {
        tx,
        mut rx,
        pool_tx,
        pool_rx,
    } = queue;
    // Cancelled by the caller's token, or here when a transport stops on its own.
    let stop = cancel_token.child_token();
    let mut transports = tokio::task::JoinSet::new();

    if let Some(socket) = udp_socket {
        let (tx, stop, pool_tx) = (tx.clone(), stop.clone(), pool_tx.clone());
        transports.spawn(async move {
            let result =
                udp_read_loop_beside_pipe(socket, tx, stop, buf_size, queue_size, pool_rx, pool_tx)
                    .await;
            ("UDP", result)
        });
    }
    {
        let stop = stop.clone();
        transports.spawn(async move {
            run_named_pipe_server(pipe_name, tx, stop, buf_size).await;
            ("named pipe", Ok(()))
        });
    }

    let supervise = async {
        while let Some(joined) = transports.join_next().await {
            if stop.is_cancelled() {
                continue;
            }
            match joined {
                Ok((transport, Err(e))) => {
                    error!("DogStatsD {transport} listener failed: {e}. Stopping DogStatsD.")
                }
                Ok((transport, Ok(()))) => {
                    error!(
                        "DogStatsD {transport} listener stopped unexpectedly. Stopping DogStatsD."
                    )
                }
                Err(e) => error!("DogStatsD listener task failed: {e}. Stopping DogStatsD."),
            }
            stop.cancel();
        }
    };

    tokio::join!(
        supervise,
        process_loop(&mut rx, &stop, aggregator, rules, pool_tx)
    );
}

/// Named Pipe server - accepts client connections and forwards metrics.
///
/// Uses a multi-instance approach (like winio in the main agent):
/// - Creates new server instance for each client
/// - Spawns task to handle each client
///
/// Clients send complete messages straight into the processing queue. When the queue is full,
/// messages are dropped, as the UDP reader does.
#[cfg(all(windows, feature = "windows-pipes"))]
async fn run_named_pipe_server(
    pipe_name: Arc<String>,
    sender: tokio::sync::mpsc::Sender<Packet>,
    cancel_token: tokio_util::sync::CancellationToken,
    buf_size: usize,
) {
    loop {
        if cancel_token.is_cancelled() {
            break;
        }

        // Create new named pipe server
        let server = match ServerOptions::new().create(&*pipe_name) {
            Ok(s) => {
                debug!("Created pipe server instance '{}' in byte mode", pipe_name);
                s
            }
            Err(e) => {
                error!("Failed to create pipe '{}': {}", pipe_name, e);
                tokio::select! {
                    _ = tokio::time::sleep(tokio::time::Duration::from_secs(1)) => continue,
                    _ = cancel_token.cancelled() => break,
                }
            }
        };

        // Wait for client connection (cancellable)
        let connect_result = tokio::select! {
            result = server.connect() => result,
            _ = cancel_token.cancelled() => break,
        };

        if let Err(e) = connect_result {
            error!("Connection failed on '{}': {}", pipe_name, e);
            continue;
        }

        debug!("Client connected to '{}'", pipe_name);

        // Spawn task to handle this client
        let sender_clone = sender.clone();
        let cancel_clone = cancel_token.clone();
        let pipe_name_clone = pipe_name.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; buf_size];
            let mut server = server;
            // Byte mode requires manual buffering to handle messages split across reads
            // so let's track where we're writing each read in the buffer
            let mut start_write_index = 0;
            let mut dropped: u64 = 0;

            loop {
                let read_result = tokio::select! {
                    result = server.read(&mut buf[start_write_index..]) => result,
                    _ = cancel_clone.cancelled() => break,
                };

                let bytes_read = match read_result {
                    Err(e) => {
                        error!("Read error on '{}': {}", pipe_name_clone, e);
                        break;
                    }
                    Ok(0) => {
                        debug!("Client disconnected from '{}'", pipe_name_clone);
                        break;
                    }
                    Ok(n) => n,
                };

                let end_index = start_write_index + bytes_read;

                // From the start of the buffer to the end of the last complete message
                let complete_message_size = buf[..end_index]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map(|pos| pos + 1) // \n is part of that last message, so +1
                    .unwrap_or(0);

                if complete_message_size > 0 {
                    // Send complete messages
                    let packet = Packet {
                        buf: buf[..complete_message_size].to_vec(),
                        len: complete_message_size,
                        source: MessageSource::NamedPipe(pipe_name_clone.clone()),
                    };
                    match sender_clone.try_send(packet) {
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            dropped += 1;
                            if dropped.is_power_of_two() {
                                debug!(
                                    "DogStatsD queue full, {} messages from '{}' dropped so far",
                                    dropped, pipe_name_clone
                                );
                            }
                        }
                        Err(e) => {
                            error!("Failed to send data from '{}': {}", pipe_name_clone, e);
                            break;
                        }
                        Ok(()) => {
                            if std::str::from_utf8(&buf[..complete_message_size]).is_ok() {
                                debug!(
                                    "Sent {} bytes from '{}'",
                                    complete_message_size, pipe_name_clone
                                );
                            }
                        }
                    }
                }

                // Complete message has been sent, so we can write over it.
                start_write_index = end_index - complete_message_size;

                // If the message is bigger than the buffer size, drop it and go on.
                if start_write_index >= buf_size {
                    start_write_index = 0;
                } else if start_write_index > 0 {
                    // Keep incomplete data in the buffer
                    buf.copy_within(complete_message_size..end_index, 0);
                }
            }
            if dropped > 0 {
                error!(
                    "DogStatsD named pipe client on '{}' disconnected, {} messages dropped",
                    pipe_name_clone, dropped
                );
            }
            // Server instance is dropped here, automatically cleaned up
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::aggregator::AggregatorService;
    use crate::dogstatsd::{BufferReader, DogStatsD};
    use crate::metric::EMPTY_TAGS;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use tracing_test::traced_test;

    use super::*;

    #[test]
    fn test_classify_dropped() {
        // (message, dropped by default, dropped with histograms_and_sets)
        let cases = [
            ("m:1|c", None, None),
            ("m:1|h", Some(Dropped::Histogram), None),
            ("m:0.5|ms|#env:dev", Some(Dropped::Timing), None),
            ("users:alice|s", Some(Dropped::Set), None),
            (
                "_sc|servicecheck|0",
                Some(Dropped::ServiceCheck),
                Some(Dropped::ServiceCheck),
            ),
            (
                "_e{5,10}:event|test event",
                Some(Dropped::Event),
                Some(Dropped::Event),
            ),
        ];
        for (m, by_default, with_histograms) in cases {
            for (histograms_and_sets, expected) in [(false, by_default), (true, with_histograms)] {
                let dropped = match classify(m, histograms_and_sets) {
                    Err(Rejected::Dropped(kind)) => Some(kind),
                    Ok(_) => None,
                    Err(Rejected::Invalid(e)) => panic!("{m}: {e}"),
                };
                assert_eq!(
                    dropped, expected,
                    "{m} histograms_and_sets={histograms_and_sets}"
                );
            }
        }
        assert!(matches!(
            classify("m:x|c", false),
            Err(Rejected::Invalid(_))
        ));
        assert!(matches!(
            classify("m:1|q", false),
            Err(Rejected::Invalid(_))
        ));
    }

    #[test]
    fn test_drop_warnings_once_per_kind() {
        let warnings = DropWarnings::new();
        assert!(warnings.first(Dropped::Timing));
        assert!(!warnings.first(Dropped::Timing));
        assert!(warnings.first(Dropped::Event));
    }

    #[tokio::test]
    async fn test_dogstatsd_multi_distribution() {
        let response = setup_and_consume_dogstatsd(
            "single_machine_performance.rouster.api.series_v2.payload_size_bytes:269942|d|T1656581409
single_machine_performance.rouster.metrics_min_timestamp_latency:1426.90870216|d|T1656581409
single_machine_performance.rouster.metrics_max_timestamp_latency:1376.90870216|d|T1656581409
", None
        )
        .await;

        assert_eq!(response.distributions.len(), 1);
        assert_eq!(response.distributions[0].sketches.len(), 3);
        assert_eq!(response.series.len(), 0);
    }

    #[tokio::test]
    async fn test_dogstatsd_multi_metric() {
        let mut now: i64 = std::time::UNIX_EPOCH
            .elapsed()
            .expect("unable to poll clock, unrecoverable")
            .as_secs()
            .try_into()
            .unwrap_or_default();
        now = (now / 10) * 10;

        let response = setup_and_consume_dogstatsd(
            format!(
                "metric3:3|c|#tag3:val3,tag4:val4\nmetric1:1|c\nmetric2:2|c|#tag2:val2|T{:}\n",
                now,
            )
            .as_str(),
            None,
        )
        .await;

        assert_eq!(response.series.len(), 1);
        assert_eq!(response.series[0].series.len(), 3);
        assert_eq!(response.distributions.len(), 0);
    }

    #[tokio::test]
    async fn test_dogstatsd_go_agent_rules() {
        let rules = MessageRules {
            histograms_and_sets: true,
            drop_host_tag: true,
            metric_names: Some(MetricNameRules::new(
                "ns",
                vec![],
                &["ns.s".to_string()],
                false,
            )),
            ..MessageRules::default()
        };
        let response = consume_with_rules("h:5|h|#host:a,k:v\ns:x|s\ng:1|g|#host:b", rules).await;
        let mut got: Vec<(String, Vec<String>)> = response.series[0]
            .series
            .iter()
            .map(|m| (m.metric.to_string(), m.tags.clone()))
            .collect();
        got.sort();
        let kv = vec!["k:v".to_string()];
        let want = vec![
            ("ns.g".to_string(), vec![]),
            ("ns.h.95percentile".to_string(), kv.clone()),
            ("ns.h.avg".to_string(), kv.clone()),
            ("ns.h.count".to_string(), kv.clone()),
            ("ns.h.max".to_string(), kv.clone()),
            ("ns.h.median".to_string(), kv.clone()),
        ];
        assert_eq!(got, want);
    }

    #[tokio::test]
    async fn test_dogstatsd_go_options() {
        let rules = MessageRules {
            histograms_and_sets: true,
            go: GoMessageOptions {
                eol_required_udp: true,
                histogram_copy_prefix: Some("copy.".to_string()),
            },
            ..MessageRules::default()
        };
        let response =
            consume_with_rules("h:5|h|@0.5\nms:2|ms\ng:1|g\nunterminated:1|g", rules).await;
        let mut series: Vec<String> = response.series[0]
            .series
            .iter()
            .map(|m| m.metric.to_string())
            .filter(|n| !n.starts_with("h.") && !n.starts_with("ms."))
            .collect();
        series.sort();
        assert_eq!(series, vec!["g".to_string()]);
        let mut copies: Vec<(String, u64)> = response.distributions[0]
            .sketches
            .iter()
            .map(|s| (s.metric.clone(), s.dogsketches[0].cnt as u64))
            .collect();
        copies.sort();
        assert_eq!(
            copies,
            vec![("copy.h".to_string(), 2), ("copy.ms".to_string(), 1)]
        );
    }

    #[tokio::test]
    async fn test_dogstatsd_single_metric() {
        let response = setup_and_consume_dogstatsd("metric123:99123|c|T1656581409", None).await;

        assert_eq!(response.series.len(), 1);
        assert_eq!(response.series[0].series.len(), 1);
        assert_eq!(response.distributions.len(), 0);
    }

    #[tokio::test]
    #[traced_test]
    async fn test_dogstatsd_filter_service_check() {
        let response = setup_and_consume_dogstatsd("_sc|servicecheck|0", None).await;

        assert!(!logs_contain("Failed to parse metric"));
        assert_eq!(response.series.len(), 0);
        assert_eq!(response.distributions.len(), 0);
    }

    #[tokio::test]
    #[traced_test]
    async fn test_dogstatsd_filter_event() {
        let response = setup_and_consume_dogstatsd("_e{5,10}:event|test event", None).await;

        assert!(!logs_contain("Failed to parse metric"));
        assert_eq!(response.series.len(), 0);
        assert_eq!(response.distributions.len(), 0);
    }

    #[tokio::test]
    async fn test_dogstatsd_with_namespace() {
        let response =
            setup_and_consume_dogstatsd("my.metric:42|c", Some("custom.namespace".to_string()))
                .await;

        assert_eq!(response.series.len(), 1);
        assert_eq!(response.series[0].series.len(), 1);
        assert!(
            response.series[0].series[0]
                .metric
                .starts_with("custom.namespace.my.metric")
        );
    }

    #[tokio::test]
    async fn test_dogstatsd_filter_lambda_enhanced_invocations() {
        let response = setup_and_consume_dogstatsd(
            "aws.lambda.enhanced.invocations:1|c\ncustom.metric:5|c\n",
            None,
        )
        .await;

        // aws.lambda.enhanced.invocations should be filtered out
        assert_eq!(response.series.len(), 1);
        assert_eq!(response.series[0].series.len(), 1);
        assert!(
            response.series[0].series[0]
                .metric
                .starts_with("custom.metric")
        );
    }

    #[tokio::test]
    async fn test_create_udp_socket_default_so_rcvbuf() {
        let socket = super::create_udp_socket("127.0.0.1:0", None).await.unwrap();
        let std_socket = socket.into_std().unwrap();
        let s2 = socket2::Socket::from(std_socket);
        let buf_size = s2.recv_buffer_size().unwrap();
        assert!(buf_size > 0, "default SO_RCVBUF should be non-zero");
    }

    #[tokio::test]
    async fn test_create_udp_socket_custom_so_rcvbuf() {
        let requested: usize = 262_144;
        let socket = super::create_udp_socket("127.0.0.1:0", Some(requested))
            .await
            .unwrap();
        let std_socket = socket.into_std().unwrap();
        let s2 = socket2::Socket::from(std_socket);
        let actual = s2.recv_buffer_size().unwrap();
        // The kernel may double the value (Linux) or cap it, but it should
        // be at least as large as the requested size.
        assert!(
            actual >= requested,
            "SO_RCVBUF actual ({}) should be >= requested ({})",
            actual,
            requested
        );
    }

    #[tokio::test]
    async fn test_dogstatsd_custom_buffer_size() {
        // Use a large buffer to verify custom buf_size is wired through.
        // The MirrorTest reader copies data into the caller's buffer, so
        // a payload that fits within the custom size should parse correctly.
        let payload = "large.buf.metric:1|c\nlarge.buf.metric2:2|c\n";
        let custom_buf_size: usize = 16384;

        let (service, handle) =
            AggregatorService::new(EMPTY_TAGS, 1_024).expect("aggregator service creation failed");
        let service_task = tokio::spawn(service.run());
        let cancel_token = tokio_util::sync::CancellationToken::new();

        let mut dogstatsd = DogStatsD {
            cancel_token,
            aggregator_handle: handle.clone(),
            transport: Transport::Reader(BufferReader::MirrorTest(
                payload.as_bytes().to_vec(),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 0),
            )),
            rules: MessageRules::default(),
            buf_size: custom_buf_size,
            queue_size: DEFAULT_QUEUE_SIZE,
        };
        dogstatsd.consume_statsd().await;

        let response = handle.flush().await.expect("Failed to flush");
        assert_eq!(response.series.len(), 1);
        assert_eq!(response.series[0].series.len(), 2);

        handle.shutdown().expect("Failed to shutdown");
        service_task.await.expect("Service task failed");
    }

    #[tokio::test]
    #[traced_test]
    async fn test_dogstatsd_zero_buffer_size_falls_back_to_default() {
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let (service, handle) =
            AggregatorService::new(EMPTY_TAGS, 1_024).expect("aggregator service creation failed");
        tokio::spawn(service.run());

        let config = super::DogStatsDConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            metric_namespace: None,
            #[cfg(all(windows, feature = "windows-pipes"))]
            windows_pipe_name: None,
            so_rcvbuf: None,
            buffer_size: Some(0),
            queue_size: None,
            histograms_and_sets: false,
            drop_host_tag: false,
            metric_names: None,
        };

        let dogstatsd = DogStatsD::new(&config, handle.clone(), cancel_token).await;
        assert_eq!(dogstatsd.buf_size, super::DEFAULT_BUFFER_SIZE);
        assert!(logs_contain("buffer_size cannot be 0"));

        handle.shutdown().expect("Failed to shutdown");
    }

    async fn setup_and_consume_dogstatsd(
        statsd_string: &str,
        metric_namespace: Option<String>,
    ) -> crate::aggregator::FlushResponse {
        let rules = MessageRules {
            namespace: metric_namespace,
            ..MessageRules::default()
        };
        consume_with_rules(statsd_string, rules).await
    }

    async fn consume_with_rules(
        statsd_string: &str,
        rules: MessageRules,
    ) -> crate::aggregator::FlushResponse {
        // Create the aggregator service
        let (service, handle) =
            AggregatorService::new(EMPTY_TAGS, 1_024).expect("aggregator service creation failed");

        // Start the service in a background task
        let service_task = tokio::spawn(service.run());

        let cancel_token = tokio_util::sync::CancellationToken::new();

        let mut dogstatsd = DogStatsD {
            cancel_token,
            aggregator_handle: handle.clone(),
            transport: Transport::Reader(BufferReader::MirrorTest(
                statsd_string.as_bytes().to_vec(),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(111, 112, 113, 114)), 0),
            )),
            rules,
            buf_size: DEFAULT_BUFFER_SIZE,
            queue_size: DEFAULT_QUEUE_SIZE,
        };
        dogstatsd.consume_statsd().await;

        // Get the metrics via flush
        let response = handle.flush().await.expect("Failed to flush");

        // Shutdown the service
        handle.shutdown().expect("Failed to shutdown");
        service_task.await.expect("Service task failed");

        response
    }

    #[tokio::test]
    #[traced_test]
    async fn test_dogstatsd_non_utf8_packet_does_not_panic() {
        let (service, handle) =
            AggregatorService::new(EMPTY_TAGS, 1_024).expect("aggregator service creation failed");
        let service_task = tokio::spawn(service.run());

        // 0xFF 0xFE are invalid UTF-8 bytes
        let invalid_bytes: &[u8] = &[0xFF, 0xFE, b':', b'1', b'|', b'c'];
        let src =
            MessageSource::Network(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 0));
        process_packet(invalid_bytes, &src, &handle, &MessageRules::default());

        assert!(logs_contain("Received non-UTF-8 packet"));

        // No metrics should have been inserted
        let response = handle.flush().await.expect("Failed to flush");
        assert_eq!(response.series.len(), 0);
        assert_eq!(response.distributions.len(), 0);

        handle.shutdown().expect("Failed to shutdown");
        service_task.await.expect("Service task failed");
    }
}
