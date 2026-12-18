// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTLP/gRPC server that feeds the log aggregator.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::{
    LogsService, LogsServiceServer,
};
use opentelemetry_proto::tonic::collector::logs::v1::{
    ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use opentelemetry_proto::tonic::collector::metrics::v1::metrics_service_server::{
    MetricsService, MetricsServiceServer,
};
use opentelemetry_proto::tonic::collector::metrics::v1::{
    ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use opentelemetry_proto::tonic::collector::trace::v1::trace_service_server::{
    TraceService, TraceServiceServer,
};
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Request, Response, Status};
use tracing::error;

use super::mapping::{BaseFields, translate};
use crate::aggregator::AggregatorHandle;

/// Receives OTLP log exports and queues them on the aggregator.
struct LogsReceiver {
    handle: AggregatorHandle,
    base: BaseFields,
}

#[tonic::async_trait]
impl LogsService for LogsReceiver {
    async fn export(
        &self,
        request: Request<ExportLogsServiceRequest>,
    ) -> Result<Response<ExportLogsServiceResponse>, Status> {
        let entries = translate(request.get_ref(), now_ms(), &self.base);
        let count = entries.len();
        self.handle.insert_batch(entries).map_err(|e| {
            error!("OTLP logs server: failed to insert {count} log entries: {e}");
            Status::unavailable(e)
        })?;
        Ok(Response::new(ExportLogsServiceResponse {
            partial_success: None,
        }))
    }
}

/// Accepts trace and metric exports and drops them, so the host's exporters see success.
struct Discard;

#[tonic::async_trait]
impl TraceService for Discard {
    async fn export(
        &self,
        _request: Request<ExportTraceServiceRequest>,
    ) -> Result<Response<ExportTraceServiceResponse>, Status> {
        Ok(Response::new(ExportTraceServiceResponse {
            partial_success: None,
        }))
    }
}

#[tonic::async_trait]
impl MetricsService for Discard {
    async fn export(
        &self,
        _request: Request<ExportMetricsServiceRequest>,
    ) -> Result<Response<ExportMetricsServiceResponse>, Status> {
        Ok(Response::new(ExportMetricsServiceResponse {
            partial_success: None,
        }))
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// OTLP/gRPC server on `127.0.0.1` that sends received logs to the aggregator.
pub struct OtlpLogsServer {
    incoming: TcpIncoming,
    handle: AggregatorHandle,
    base: BaseFields,
}

impl OtlpLogsServer {
    /// Binds `127.0.0.1:<port>`, or returns an error if the port is in use.
    pub fn bind(port: u16, handle: AggregatorHandle, base: BaseFields) -> std::io::Result<Self> {
        let incoming = TcpIncoming::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))?;
        Ok(Self {
            incoming,
            handle,
            base,
        })
    }

    /// The address the server is bound to
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.incoming.local_addr()
    }

    /// Serves OTLP exports until the process exits. Logs an error and returns if the server fails.
    pub async fn serve(self) {
        let result = Server::builder()
            .add_service(LogsServiceServer::new(LogsReceiver {
                handle: self.handle,
                base: self.base,
            }))
            .add_service(TraceServiceServer::new(Discard))
            .add_service(MetricsServiceServer::new(Discard))
            .serve_with_incoming(self.incoming)
            .await;
        if let Err(e) = result {
            error!("OTLP logs server stopped: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aggregator::AggregatorService;
    use crate::otlp::test_util::*;
    use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
    use opentelemetry_proto::tonic::logs::v1::LogRecord;
    use serde_json::Value;

    #[tokio::test]
    async fn grpc_export_reaches_the_aggregator() {
        let (service, handle) = AggregatorService::new();
        tokio::spawn(service.run());
        let base = BaseFields {
            service: Some("svc".into()),
            hostname: Some(String::new()),
            tags: Some("env:test".into()),
            ..Default::default()
        };
        let server = OtlpLogsServer::bind(0, handle.clone(), base).expect("bind");
        let addr = server.local_addr().expect("local addr");
        tokio::spawn(server.serve());

        let mut client = LogsServiceClient::connect(format!("http://{addr}"))
            .await
            .expect("connect");
        let record = LogRecord {
            severity_text: "Warning".into(),
            body: body("over grpc"),
            ..Default::default()
        };
        client
            .export(request(vec![], named_scope("x"), record))
            .await
            .expect("export");

        let batches = handle.get_batches().await.expect("batches");
        assert_eq!(batches.len(), 1);
        let entries: Vec<Value> = serde_json::from_slice(&batches[0]).expect("json");
        assert_eq!(entries.len(), 1);
        let message: Value =
            serde_json::from_str(entries[0]["message"].as_str().expect("message string"))
                .expect("message json");
        assert_eq!(message["message"], "over grpc");
        assert_eq!(message["otel.scope.name"], "x");
        assert_eq!(entries[0]["status"], "Warning");
        assert_eq!(entries[0]["service"], "svc");
        assert_eq!(entries[0]["hostname"], "");
        assert_eq!(entries[0]["ddtags"], "env:test");
    }
}
