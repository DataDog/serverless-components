// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTLP receivers, a small part of Go's embedded OTel pipeline. HTTP
//! (`DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_ENDPOINT`): `POST /v1/metrics` in protobuf or JSON,
//! and `POST /v1/traces` for the trace agent's OTLP handler, on one listener as in Go. gRPC
//! (`DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_GRPC_ENDPOINT`): the metrics service's `Export`.
//! Metrics are translated by `otlp_metrics` and, like Go's batch processor (200 ms) and
//! serializer exporter, sent on their own, not through the aggregator.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use datadog_protos::metrics::{Dogsketch, Metadata, Origin, Sketch as ProtoSketch, SketchPayload};
use dogstatsd::datadog::{PointType, Series};
use dogstatsd::flusher::Flusher;
use http_body::Frame;
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use prost::Message as _;
use protobuf::MessageField;
use tracing::{debug, error};

use crate::otlp_metrics::{Kind, Output, Translator};

/// Go's `MetricSourceOpenTelemetryCollectorUnknown` origin product.
const OTLP_ORIGIN_PRODUCT: u32 = 19;
/// Go's batch processor `flush_timeout`.
const BATCH_TIMEOUT: Duration = Duration::from_millis(200);
const GRPC_EXPORT_PATH: &str = "/opentelemetry.proto.collector.metrics.v1.MetricsService/Export";

/// Translates OTLP metrics and sends them in batches to every metrics endpoint.
#[derive(Clone)]
pub struct Pipeline {
    translator: Arc<Mutex<Translator>>,
    pending: Arc<Mutex<Option<Output>>>,
    flushers: Vec<Flusher>,
}

impl Pipeline {
    pub fn new(flushers: Vec<Flusher>) -> Pipeline {
        let start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or_default();
        Pipeline {
            translator: Arc::new(Mutex::new(Translator::new(start))),
            pending: Arc::default(),
            flushers,
        }
    }

    /// Translates `request` and queues it; the first request of a batch sends it 200 ms later.
    fn consume(&self, request: &ExportMetricsServiceRequest) {
        let mapped = {
            let mut t = self
                .translator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            t.map(request)
        };
        let output = match mapped {
            Ok(o) => o,
            Err(e) => {
                error!("datadog-init: OTLP metrics dropped: {e}");
                return;
            }
        };
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match pending.as_mut() {
            Some(p) => {
                p.series.extend(output.series);
                p.sketches.extend(output.sketches);
            }
            None => {
                *pending = Some(output);
                let this = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(BATCH_TIMEOUT).await;
                    this.flush().await;
                });
            }
        }
    }

    /// Sends the pending batch, if any.
    pub async fn flush(&self) {
        let Some(output) = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let (series, sketches) = payloads(output, now_secs());
        for f in &self.flushers {
            f.flush_metrics(vec![series.clone()], sketches.clone())
                .await;
        }
    }
}

/// One batch as Go's serializer exporter sends it: every point as its own series, then its
/// `datadog.agent.otlp.metrics` and `datadog.otel.gateway.configured` gauges; sketches in one
/// payload, if any.
fn payloads(output: Output, now: u64) -> (Series, Vec<SketchPayload>) {
    let mut series = Series::default();
    for s in output.series {
        let kind = match s.kind {
            Kind::Count => PointType::Count,
            Kind::Rate => PointType::Rate,
            Kind::Gauge => PointType::Gauge,
        };
        series.extend(Series::point(
            &s.name,
            kind,
            s.value,
            s.ts,
            s.tags,
            OTLP_ORIGIN_PRODUCT,
        ));
    }
    for (name, value) in [
        ("datadog.agent.otlp.metrics", 1.0),
        ("datadog.otel.gateway.configured", 0.0),
    ] {
        series.extend(Series::agent_gauge(
            name,
            value,
            now,
            Vec::new(),
            "System",
            10,
        ));
    }
    let mut payload = SketchPayload::new();
    for s in output.sketches {
        let mut dogsketch = Dogsketch::default();
        s.sketch.merge_to_dogsketch(&mut dogsketch);
        dogsketch.set_ts(s.ts);
        let mut sketch = ProtoSketch::default();
        sketch.set_metric(s.name);
        sketch.set_tags(s.tags);
        sketch.set_dogsketches(vec![dogsketch]);
        let mut origin = Origin::new();
        origin.origin_product = OTLP_ORIGIN_PRODUCT;
        sketch.set_metadata(Metadata {
            origin: MessageField::some(origin),
            ..Default::default()
        });
        payload.sketches.push(sketch);
    }
    let sketches = if payload.sketches.is_empty() {
        Vec::new()
    } else {
        vec![payload]
    };
    (series, sketches)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Listens on `endpoint` (`host:port`) for OTLP/HTTP in the background. Traces are forwarded to
/// the trace receiver on `receiver_port`.
pub fn start_http(endpoint: String, pipeline: Pipeline, receiver_port: u16) {
    let client = reqwest::Client::new();
    let traces_url = format!("http://127.0.0.1:{receiver_port}/v0.7/traces");
    tokio::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(&endpoint).await {
            Ok(l) => l,
            Err(e) => {
                error!("datadog-init: OTLP receiver can't listen on {endpoint}: {e}");
                return;
            }
        };
        debug!("datadog-init: OTLP HTTP receiver listening on {endpoint}");
        while let Ok((stream, _)) = listener.accept().await {
            let pipeline = pipeline.clone();
            let (client, traces_url) = (client.clone(), traces_url.clone());
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let pipeline = pipeline.clone();
                    let (client, traces_url) = (client.clone(), traces_url.clone());
                    async move {
                        if req.uri().path() == "/v1/traces" {
                            datadog_trace_agent::otlp::handle(req, client, traces_url).await
                        } else {
                            serve_http(req, pipeline).await
                        }
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
}

async fn serve_http(
    req: Request<Incoming>,
    pipeline: Pipeline,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let reply = |status: StatusCode, content_type: &str, body: &str| {
        Ok(Response::builder()
            .status(status)
            .header(hyper::header::CONTENT_TYPE, content_type)
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap_or_default())
    };
    if req.method() != Method::POST || req.uri().path() != "/v1/metrics" {
        return reply(StatusCode::NOT_FOUND, "text/plain", "");
    }
    let json = req
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let Ok(body) = req.collect().await.map(|b| b.to_bytes()) else {
        return reply(StatusCode::BAD_REQUEST, "text/plain", "");
    };
    let request = if json {
        crate::otlp_metrics::from_json(&body)
    } else {
        ExportMetricsServiceRequest::decode(body.as_ref()).map_err(|e| e.to_string())
    };
    match request {
        Ok(r) => pipeline.consume(&r),
        Err(e) => return reply(StatusCode::BAD_REQUEST, "text/plain", &e),
    }
    // Go answers with an empty ExportMetricsServiceResponse.
    if json {
        reply(
            StatusCode::OK,
            "application/json",
            r#"{"partialSuccess":{}}"#,
        )
    } else {
        reply(StatusCode::OK, "application/x-protobuf", "")
    }
}

/// Listens on `endpoint` for OTLP/gRPC metrics in the background (HTTP/2, uncompressed
/// messages).
pub fn start_grpc(endpoint: String, pipeline: Pipeline) {
    tokio::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(&endpoint).await {
            Ok(l) => l,
            Err(e) => {
                error!("datadog-init: OTLP gRPC receiver can't listen on {endpoint}: {e}");
                return;
            }
        };
        debug!("datadog-init: OTLP gRPC receiver listening on {endpoint}");
        while let Ok((stream, _)) = listener.accept().await {
            let pipeline = pipeline.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let pipeline = pipeline.clone();
                    async move { serve_grpc(req, pipeline).await }
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
}

async fn serve_grpc(
    req: Request<Incoming>,
    pipeline: Pipeline,
) -> Result<Response<Grpc>, Infallible> {
    // gRPC status codes.
    const OK: u8 = 0;
    const INVALID_ARGUMENT: u8 = 3;
    const UNIMPLEMENTED: u8 = 12;
    let respond = |status: u8, message: Option<Bytes>| {
        Ok(Response::builder()
            .header(hyper::header::CONTENT_TYPE, "application/grpc")
            .body(Grpc::new(message, status))
            .unwrap_or_else(|_| Response::new(Grpc::new(None, status))))
    };
    if req.uri().path() != GRPC_EXPORT_PATH {
        return respond(UNIMPLEMENTED, None);
    }
    let Ok(body) = req.collect().await.map(|b| b.to_bytes()) else {
        return respond(INVALID_ARGUMENT, None);
    };
    match grpc_message(&body)
        .and_then(|m| ExportMetricsServiceRequest::decode(m).map_err(|e| e.to_string()))
    {
        Ok(r) => {
            pipeline.consume(&r);
            // An empty ExportMetricsServiceResponse.
            respond(OK, Some(Bytes::new()))
        }
        Err(e) => {
            debug!("datadog-init: OTLP gRPC request not read: {e}");
            respond(INVALID_ARGUMENT, None)
        }
    }
}

/// The message of a unary gRPC request: a compressed flag, a 4-byte length, the message.
fn grpc_message(body: &[u8]) -> Result<&[u8], String> {
    let [flag, a, b, c, d, rest @ ..] = body else {
        return Err("short gRPC frame".into());
    };
    if *flag != 0 {
        return Err("compressed gRPC messages are not supported".into());
    }
    let len = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
    rest.get(..len)
        .ok_or_else(|| "truncated gRPC frame".to_string())
}

/// A unary gRPC response body: the framed message, if any, then the `grpc-status` trailer.
pub struct Grpc {
    message: Option<Bytes>,
    status: Option<u8>,
}

impl Grpc {
    fn new(message: Option<Bytes>, status: u8) -> Grpc {
        let message = message.map(|m| {
            let mut framed = Vec::with_capacity(m.len() + 5);
            framed.push(0);
            framed.extend_from_slice(&(m.len() as u32).to_be_bytes());
            framed.extend_from_slice(&m);
            Bytes::from(framed)
        });
        Grpc {
            message,
            status: Some(status),
        }
    }
}

impl http_body::Body for Grpc {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if let Some(m) = self.message.take() {
            return Poll::Ready(Some(Ok(Frame::data(m))));
        }
        if let Some(status) = self.status.take() {
            let mut trailers = HeaderMap::new();
            trailers.insert(
                "grpc-status",
                hyper::header::HeaderValue::from(u16::from(status)),
            );
            return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
        }
        Poll::Ready(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otlp_metrics::{Serie, Sketch};

    #[test]
    fn payloads_add_go_telemetry_series() {
        let output = Output {
            series: vec![Serie {
                name: "m".into(),
                kind: Kind::Count,
                ts: 1_700_000_000,
                value: 4.0,
                tags: vec!["z:1".into(), "a:2".into()],
            }],
            sketches: vec![Sketch {
                name: "h".into(),
                tags: vec!["k:h".into()],
                ts: 1_700_000_000,
                sketch: ddsketch::DDSketch::default(),
            }],
        };
        let (series, sketches) = payloads(output, 1_800_000_000);
        let json = serde_json::to_value(&series).unwrap();
        let names: Vec<&str> = json["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["metric"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "m",
                "datadog.agent.otlp.metrics",
                "datadog.otel.gateway.configured"
            ]
        );
        assert_eq!(json["series"][0]["tags"], serde_json::json!(["z:1", "a:2"]));
        let s = &sketches[0].sketches[0];
        assert_eq!(
            (s.metric.as_str(), s.tags.clone()),
            ("h", vec!["k:h".to_string()])
        );
        assert_eq!(s.metadata.origin.origin_product, OTLP_ORIGIN_PRODUCT);
        assert_eq!(s.dogsketches[0].ts, 1_700_000_000);
    }

    #[test]
    fn grpc_frames() {
        // (body) -> message
        let cases: [(&[u8], Result<&[u8], ()>); 4] = [
            (&[0, 0, 0, 0, 2, 7, 8], Ok(&[7, 8])),
            (&[0, 0, 0, 0, 3, 7, 8], Err(())),
            (&[1, 0, 0, 0, 0], Err(())),
            (&[0, 0], Err(())),
        ];
        for (body, want) in cases {
            assert_eq!(grpc_message(body).map_err(|_| ()), want, "{body:?}");
        }
    }
}
