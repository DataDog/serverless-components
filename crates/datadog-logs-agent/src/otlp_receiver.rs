// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTLP logs gRPC server and mapping.
//!
//! This module receives OTLP log records over gRPC and maps them to Datadog intake entries.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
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
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use serde_json::{Map, Value};
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Request, Response, Status};
use tracing::{debug, error};

use crate::aggregator::AggregatorHandle;
use crate::intake_entry::IntakeEntry;

// OTEL* constants specify the keys of the attributes that will be used to preserve the original OpenTelemetry logs attributes
const OTEL_TRACE_ID: &str = "otel.trace_id";
const OTEL_SPAN_ID: &str = "otel.span_id";
const OTEL_SEVERITY_NUMBER: &str = "otel.severity_number";
const OTEL_SEVERITY_TEXT: &str = "otel.severity_text";
const OTEL_TIMESTAMP: &str = "otel.timestamp";
const OTEL_SCOPE_NAME: &str = "otel.scope.name";
const OTEL_SCOPE_VERSION: &str = "otel.scope.version";
const OTEL_EVENT_NAME: &str = "otel.event_name";
// DD* constants specify the keys of the attributes that will be used to represent Datadog counterparts to the OpenTelemetry Logs attributes
const DD_TRACE_ID: &str = "dd.trace_id";
const DD_SPAN_ID: &str = "dd.span_id";

/// Nested maps deeper than this are kept as a JSON string
const MAX_FLATTEN_DEPTH: usize = 10;

/// Attribute names that would duplicate a typed IntakeEntry field when flattened into the JSON object
const RESERVED_KEYS: [&str; 7] = [
    "message",
    "timestamp",
    "hostname",
    "service",
    "ddsource",
    "ddtags",
    "status",
];

/// Resource attribute prefixes that are not copied onto the entry
const SKIPPED_RESOURCE_PREFIXES: [&str; 2] = ["service.", "telemetry.sdk."];

/// Values the Functions host puts in `status` for an invocation result or health check
const HOST_STATUS_VALUES: [&str; 5] = ["Succeeded", "Failed", "Degraded", "Healthy", "Unhealthy"];

/// An attribute whose value is missing
static EMPTY_VALUE: AnyValue = AnyValue { value: None };

fn value_of(kv: &KeyValue) -> &AnyValue {
    kv.value.as_ref().unwrap_or(&EMPTY_VALUE)
}

/// Converts the severity number to a log level
/// <https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/logs/data-model.md#field-severitynumber>
/// This is not exactly Datadog log levels, but derived from range name from above link
/// See <https://docs.datadoghq.com/logs/log_configuration/processors/log_status_remapper/> for details on how it maps to Datadog levels
fn status_from_severity_number(severity: i32) -> &'static str {
    match severity {
        ..=4 => "trace",
        5..=8 => "debug",
        9..=12 => "info",
        13..=16 => "warn",
        17..=20 => "error",
        21..=24 => "fatal",
        _ => "error",
    }
}

/// Plain decimal for 1e-6 <= |f| < 1e21, otherwise `e` notation with a signed exponent (1e+21, 1.5e-7).
fn double_as_string(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let abs = f.abs();
    if abs != 0.0 && !(1e-6..1e21).contains(&abs) {
        let s = format!("{f:e}");
        if s.contains("e-") {
            s
        } else {
            s.replacen('e', "e+", 1)
        }
    } else {
        format!("{f}")
    }
}

/// Converts an OTLP AnyValue to a JSON value.
/// <https://pkg.go.dev/go.opentelemetry.io/collector/pdata/pcommon#Value.AsRaw>
fn as_raw(value: &AnyValue) -> Value {
    match value.value.as_ref() {
        None | Some(any_value::Value::StringValueStrindex(_)) => Value::Null,
        Some(any_value::Value::StringValue(s)) => Value::String(s.clone()),
        Some(any_value::Value::BoolValue(b)) => Value::Bool(*b),
        Some(any_value::Value::IntValue(i)) => Value::from(*i),
        // NaN and infinities have no JSON number form, so keep them as the text `as_string` gives.
        Some(any_value::Value::DoubleValue(d)) if !d.is_finite() => {
            Value::String(double_as_string(*d))
        }
        Some(any_value::Value::DoubleValue(d)) => {
            if d.is_finite() && d.fract() == 0.0 && d.abs() < 1e15 {
                Value::from(*d as i64)
            } else {
                serde_json::Number::from_f64(*d).map_or(Value::Null, Value::Number)
            }
        }
        Some(any_value::Value::BytesValue(b)) => Value::String(BASE64.encode(b)),
        Some(any_value::Value::ArrayValue(a)) => {
            Value::Array(a.values.iter().map(as_raw).collect())
        }
        Some(any_value::Value::KvlistValue(list)) => Value::Object(
            list.values
                .iter()
                .map(|kv| (kv.key.clone(), as_raw(value_of(kv))))
                .collect::<Map<_, _>>(),
        ),
    }
}

/// Converts an AnyValue to a String.
/// <https://pkg.go.dev/go.opentelemetry.io/collector/pdata/pcommon#Value.AsString>
fn as_string(value: &AnyValue) -> String {
    match value.value.as_ref() {
        None | Some(any_value::Value::StringValueStrindex(_)) => String::new(),
        Some(any_value::Value::StringValue(s)) => s.clone(),
        Some(any_value::Value::BoolValue(b)) => b.to_string(),
        Some(any_value::Value::IntValue(i)) => i.to_string(),
        Some(any_value::Value::DoubleValue(d)) => double_as_string(*d),
        Some(any_value::Value::BytesValue(b)) => BASE64.encode(b),
        Some(any_value::Value::ArrayValue(_) | any_value::Value::KvlistValue(_)) => {
            serde_json::to_string(&as_raw(value)).unwrap_or_default()
        }
    }
}

/// Maps become dotted keys (`a.b`), arrays stay arrays; an array element that is a map stays an object. Bytes and maps past the depth limit become strings.
fn flatten_attribute(key: &str, value: &AnyValue, depth: usize) -> Map<String, Value> {
    let mut result = Map::new();
    match value.value.as_ref() {
        Some(any_value::Value::ArrayValue(array)) => {
            let flattened = array
                .values
                .iter()
                .map(|element| {
                    let mut flat = flatten_attribute("", element, depth + 1);
                    flat.remove("").unwrap_or(Value::Object(flat))
                })
                .collect();
            result.insert(key.to_string(), Value::Array(flattened));
        }
        Some(any_value::Value::KvlistValue(list)) if depth != MAX_FLATTEN_DEPTH => {
            for kv in &list.values {
                let new_key = if key.is_empty() {
                    kv.key.clone()
                } else {
                    format!("{key}.{}", kv.key)
                };
                result.extend(flatten_attribute(&new_key, value_of(kv), depth + 1));
            }
        }
        Some(
            any_value::Value::StringValue(_)
            | any_value::Value::IntValue(_)
            | any_value::Value::BoolValue(_)
            | any_value::Value::DoubleValue(_),
        ) => {
            result.insert(key.to_string(), as_raw(value));
        }
        _ => {
            result.insert(key.to_string(), Value::String(as_string(value)));
        }
    }
    result
}

/// Converts bytes to lowercase hex text.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Converts 2 * N hex digits to N bytes.
fn decode_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let digits = s.as_bytes();
    if digits.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, [hi, lo]) in out.iter_mut().zip(pairs) {
        let hi = (*hi as char).to_digit(16)?;
        let lo = (*lo as char).to_digit(16)?;
        *byte = (hi * 16 + lo) as u8;
    }
    Some(out)
}

/// Converts a trace/span id to the 64-bit number Datadog uses: the last 8 bytes, big-endian.
/// A 16-byte trace id gives its low 64 bits, and an 8-byte span id is used whole.
fn low_u64(bytes: &[u8]) -> u64 {
    let start = bytes.len().saturating_sub(8);
    bytes[start..]
        .iter()
        .fold(0, |acc, b| (acc << 8) | u64::from(*b))
}

/// Maps one log record to a Datadog entry.
///
/// Differences from the Go agent:
/// - Resource attributes do not become tags.
/// - The time is the typed timestamp field (ms); the ns value is kept as otel.timestamp.
/// - An empty status becomes info.
/// - A status attribute that holds a Functions host result (HOST_STATUS_VALUES) is ignored; otherwise it will be mapped to the wrong level at intake.
/// - Attributes named like a typed field become `otel.<name>`, or are dropped if that name is taken.
fn transform(
    record: &LogRecord,
    resource_attrs: &[KeyValue],
    scope: Option<&InstrumentationScope>,
    now_ms: i64,
    base: &BaseFields,
) -> IntakeEntry {
    let mut attrs = Map::new();
    let mut message = String::new();
    let mut status = String::new();
    let mut ddtags = None;

    for kv in &record.attributes {
        let value = value_of(kv);
        match kv.key.to_lowercase().as_str() {
            "msg" | "message" | "log" => message = as_string(value),
            "status" | "severity" | "level" | "syslog.severity" => {
                let value = as_string(value);
                if !HOST_STATUS_VALUES
                    .iter()
                    .any(|host| host.eq_ignore_ascii_case(&value))
                {
                    status = value;
                }
            }
            "traceid" | "trace_id" | "contextmap.traceid" | "oteltraceid" => {
                let id = as_string(value);
                match decode_hex::<16>(&id) {
                    Some(bytes) => {
                        if !attrs.contains_key(DD_TRACE_ID) {
                            attrs.insert(
                                DD_TRACE_ID.to_string(),
                                low_u64(&bytes).to_string().into(),
                            );
                            attrs.insert(OTEL_TRACE_ID.to_string(), id.into());
                        }
                    }
                    None => debug!("failed to decode trace id {id:?}"),
                }
            }
            "spanid" | "span_id" | "contextmap.spanid" | "otelspanid" => {
                let id = as_string(value);
                match decode_hex::<8>(&id) {
                    Some(bytes) => {
                        if !attrs.contains_key(DD_SPAN_ID) {
                            attrs
                                .insert(DD_SPAN_ID.to_string(), low_u64(&bytes).to_string().into());
                            attrs.insert(OTEL_SPAN_ID.to_string(), id.into());
                        }
                    }
                    None => debug!("failed to decode span id {id:?}"),
                }
            }
            "ddtags" => ddtags = Some(as_string(value)),
            _ => attrs.extend(flatten_attribute(&kv.key, value, 1)),
        }
    }

    for kv in resource_attrs {
        if SKIPPED_RESOURCE_PREFIXES
            .iter()
            .any(|prefix| kv.key.starts_with(prefix))
        {
            continue;
        }
        attrs.insert(kv.key.clone(), as_string(value_of(kv)).into());
    }

    // The instrumentation scope's Name/Version are canonical but processed last, so only fill them in if a log or resource attribute hasn't already set otel.scope.name/version
    if let Some(scope) = scope {
        for kv in &scope.attributes {
            attrs.insert(kv.key.clone(), as_string(value_of(kv)).into());
        }
        if !scope.name.is_empty() && !attrs.contains_key(OTEL_SCOPE_NAME) {
            attrs.insert(OTEL_SCOPE_NAME.to_string(), scope.name.clone().into());
        }
        if !scope.version.is_empty() && !attrs.contains_key(OTEL_SCOPE_VERSION) {
            attrs.insert(OTEL_SCOPE_VERSION.to_string(), scope.version.clone().into());
        }
    }
    if record.trace_id.len() == 16 && record.trace_id.iter().any(|b| *b != 0) {
        attrs.insert(
            DD_TRACE_ID.to_string(),
            low_u64(&record.trace_id).to_string().into(),
        );
        attrs.insert(OTEL_TRACE_ID.to_string(), hex(&record.trace_id).into());
    }
    if record.span_id.len() == 8 && record.span_id.iter().any(|b| *b != 0) {
        attrs.insert(
            DD_SPAN_ID.to_string(),
            low_u64(&record.span_id).to_string().into(),
        );
        attrs.insert(OTEL_SPAN_ID.to_string(), hex(&record.span_id).into());
    }

    // We want to use the severity that the client has set on the log and let Datadog backend decide the appropriate level
    if !record.severity_text.is_empty() {
        if status.is_empty() {
            status = record.severity_text.clone();
        }
        attrs.insert(
            OTEL_SEVERITY_TEXT.to_string(),
            record.severity_text.clone().into(),
        );
    }

    if record.severity_number != 0 {
        if status.is_empty() {
            status = status_from_severity_number(record.severity_number).to_string();
        }
        attrs.insert(
            OTEL_SEVERITY_NUMBER.to_string(),
            record.severity_number.to_string().into(),
        );
    }

    let nanos = if record.time_unix_nano != 0 {
        record.time_unix_nano
    } else {
        record.observed_time_unix_nano
    };
    let timestamp = if nanos != 0 {
        // We are retaining the nano second precision in this property
        attrs.insert(OTEL_TIMESTAMP.to_string(), nanos.to_string().into());
        (nanos / 1_000_000) as i64
    } else {
        now_ms
    };

    if !record.event_name.is_empty() {
        attrs.insert(
            OTEL_EVENT_NAME.to_string(),
            record.event_name.clone().into(),
        );
    }
    // Set the Message to the Body in case it wasn't already parsed as part of the attributes
    if message.is_empty() {
        message = record.body.as_ref().map(as_string).unwrap_or_default();
    }
    if status.is_empty() {
        status = "info".to_string();
    }

    for key in RESERVED_KEYS {
        if let Some(value) = attrs.remove(key) {
            attrs.entry(format!("otel.{key}")).or_insert(value);
        }
    }

    let scope_name = attrs
        .get(OTEL_SCOPE_NAME)
        .and_then(Value::as_str)
        .unwrap_or_default();
    let ddsource = base.source_for(scope_name);
    // Intake's agent-json parser drops every root key except the typed fields, but extracts the attributes of a JSON message
    // Intake normalizes a `status` only when it's inside the message
    attrs.insert("message".into(), message.into());
    attrs.insert("status".into(), status.clone().into());
    let message = Value::Object(attrs).to_string();

    IntakeEntry {
        message,
        timestamp,
        hostname: base.hostname.clone(),
        service: base.service.clone(),
        ddsource,
        ddtags: base.tags_with(ddtags),
        status: Some(status),
        attributes: Map::new(),
    }
}

/// Maps every log record in the request. Records with no time get `now_ms` (Unix ms).
pub fn translate(
    request: &ExportLogsServiceRequest,
    now_ms: i64,
    base: &BaseFields,
) -> Vec<IntakeEntry> {
    let mut entries = Vec::new();
    for resource_logs in &request.resource_logs {
        let resource_attrs = resource_logs
            .resource
            .as_ref()
            .map_or(&[][..], |r| r.attributes.as_slice());
        for scope_logs in &resource_logs.scope_logs {
            for record in &scope_logs.log_records {
                entries.push(transform(
                    record,
                    resource_attrs,
                    scope_logs.scope.as_ref(),
                    now_ms,
                    base,
                ));
            }
        }
    }
    entries
}

/// Host category of worker stdout/stderr lines relayed by the Functions host
const CONSOLE_SCOPE: &str = "Host.Function.Console";

/// Whether a scope is the Functions host's category for application logs
fn is_app_log_scope(scope: &str) -> bool {
    scope == CONSOLE_SCOPE || (scope.starts_with("Function.") && scope.ends_with(".User"))
}

/// Fields that every forwarded entry gets
#[derive(Clone, Debug, Default)]
pub struct BaseFields {
    pub service: Option<String>,
    pub hostname: Option<String>,
    pub source: Option<String>,
    /// Comma-separated key:value tags
    pub tags: Option<String>,
    /// Source for application logs
    pub app_source: Option<String>,
}

impl BaseFields {
    fn source_for(&self, scope: &str) -> Option<String> {
        if is_app_log_scope(scope) {
            self.app_source.as_ref().or(self.source.as_ref())
        } else {
            self.source.as_ref()
        }
        .cloned()
    }

    fn tags_with(&self, own: Option<String>) -> Option<String> {
        match (&self.tags, own) {
            (Some(base), Some(own)) if !own.is_empty() => Some(format!("{base},{own}")),
            (Some(base), _) => Some(base.clone()),
            (None, own) => own,
        }
    }
}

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
    use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
    use opentelemetry_proto::tonic::common::v1::{ArrayValue, KeyValueList};
    use opentelemetry_proto::tonic::logs::v1::{ResourceLogs, ScopeLogs};
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use serde_json::json;

    const NOW_MS: i64 = 42;

    fn str_attr(key: &str, value: &str) -> KeyValue {
        attr(key, any_value::Value::StringValue(value.into()))
    }

    fn int_attr(key: &str, value: i64) -> KeyValue {
        attr(key, any_value::Value::IntValue(value))
    }

    fn double_attr(key: &str, value: f64) -> KeyValue {
        attr(key, any_value::Value::DoubleValue(value))
    }

    fn attr(key: &str, value: any_value::Value) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue { value: Some(value) }),
            ..Default::default()
        }
    }

    fn map_attr(key: &str, values: Vec<KeyValue>) -> KeyValue {
        attr(key, any_value::Value::KvlistValue(KeyValueList { values }))
    }

    fn named_scope(name: &str) -> InstrumentationScope {
        InstrumentationScope {
            name: name.into(),
            ..Default::default()
        }
    }

    fn body(text: &str) -> Option<AnyValue> {
        Some(AnyValue {
            value: Some(any_value::Value::StringValue(text.into())),
        })
    }

    fn request(
        resource: Vec<KeyValue>,
        scope: InstrumentationScope,
        record: LogRecord,
    ) -> ExportLogsServiceRequest {
        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: resource,
                    ..Default::default()
                }),
                scope_logs: vec![ScopeLogs {
                    scope: Some(scope),
                    log_records: vec![record],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    #[test]
    fn double_as_string_table() {
        let cases = [
            (1.5, "1.5"),
            (2.0, "2"),
            (0.000001, "0.000001"),
            (123456789.125, "123456789.125"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (1.5e-7, "1.5e-7"),
            (1e-10, "1e-10"),
            (-1e21, "-1e+21"),
            (-0.0, "-0"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ];
        for (input, want) in cases {
            assert_eq!(double_as_string(input), want, "{input:?}");
        }
    }

    #[test]
    fn status_from_severity_number_table() {
        let cases = [
            (-1, "trace"),
            (1, "trace"),
            (4, "trace"),
            (5, "debug"),
            (8, "debug"),
            (9, "info"),
            (12, "info"),
            (13, "warn"),
            (16, "warn"),
            (17, "error"),
            (20, "error"),
            (21, "fatal"),
            (24, "fatal"),
            (25, "error"),
        ];
        for (input, want) in cases {
            assert_eq!(status_from_severity_number(input), want, "{input}");
        }
    }

    /// The entry with the keys of its nested message at the root
    fn flat(entry: &IntakeEntry) -> Value {
        let mut got = serde_json::to_value(entry).expect("serialize entry");
        if let Ok(Value::Object(inner)) = serde_json::from_str::<Value>(&entry.message) {
            got.as_object_mut().expect("object").extend(inner);
        }
        got
    }

    #[test]
    fn translate_table() {
        struct Case {
            name: &'static str,
            resource: Vec<KeyValue>,
            scope: InstrumentationScope,
            record: LogRecord,
            want: Value,
        }
        let cases = vec![
            Case {
                name: "host line: severity text wins, time becomes ms and ns",
                resource: vec![
                    str_attr("service.name", "func-app"),
                    str_attr("cloud.region", "eastus"),
                ],
                scope: named_scope("Function.hello"),
                record: LogRecord {
                    time_unix_nano: 1_700_000_000_123_456_789,
                    severity_number: 9,
                    severity_text: "Information".into(),
                    body: body("Executing 'Functions.hello'"),
                    attributes: vec![
                        str_attr("invocationId", "inv-1"),
                        str_attr("functionName", "hello"),
                    ],
                    ..Default::default()
                },
                want: json!({
                    "message": "Executing 'Functions.hello'",
                    "timestamp": 1_700_000_000_123_i64,
                    "status": "Information",
                    "cloud.region": "eastus",
                    "functionName": "hello",
                    "invocationId": "inv-1",
                    "otel.scope.name": "Function.hello",
                    "otel.severity_number": "9",
                    "otel.severity_text": "Information",
                    "otel.timestamp": "1700000000123456789",
                }),
            },
            Case {
                name: "record trace and span ids: decimal low 64 bits and full hex",
                resource: vec![],
                scope: named_scope("Function.hello.User"),
                record: LogRecord {
                    severity_number: 17,
                    severity_text: "Error".into(),
                    body: body("payment failed"),
                    trace_id: (0x01..=0x10).collect(),
                    span_id: (0x11..=0x18).collect(),
                    attributes: vec![str_attr("exception.type", "TimeoutException")],
                    ..Default::default()
                },
                want: json!({
                    "message": "payment failed",
                    "timestamp": NOW_MS,
                    "status": "Error",
                    "dd.span_id": "1230066625199609624",
                    "dd.trace_id": "651345242494996240",
                    "exception.type": "TimeoutException",
                    "otel.scope.name": "Function.hello.User",
                    "otel.severity_number": "17",
                    "otel.severity_text": "Error",
                    "otel.span_id": "1112131415161718",
                    "otel.trace_id": "0102030405060708090a0b0c0d0e0f10",
                }),
            },
            Case {
                name: "attribute aliases set message, status and ids, case-insensitively",
                resource: vec![],
                scope: named_scope("Function.hello.User"),
                record: LogRecord {
                    body: body("ignored body"),
                    attributes: vec![
                        str_attr("Message", "from attr"),
                        str_attr("LEVEL", "WARN"),
                        str_attr("trace_id", "0123456789abcdef0123456789abcdef"),
                        str_attr("span_id", "0123456789abcdef"),
                    ],
                    ..Default::default()
                },
                want: json!({
                    "message": "from attr",
                    "timestamp": NOW_MS,
                    "status": "WARN",
                    "dd.span_id": "81985529216486895",
                    "dd.trace_id": "81985529216486895",
                    "otel.scope.name": "Function.hello.User",
                    "otel.span_id": "0123456789abcdef",
                    "otel.trace_id": "0123456789abcdef0123456789abcdef",
                }),
            },
            Case {
                name: "malformed id aliases are dropped",
                resource: vec![],
                scope: named_scope("x"),
                record: LogRecord {
                    attributes: vec![
                        str_attr("trace_id", "0123456789abcdef"),
                        str_attr("span_id", "0123456789abcde"),
                    ],
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": NOW_MS,
                    "status": "info",
                    "otel.scope.name": "x",
                }),
            },
            Case {
                name: "record attributes keep their type and nested ones are flattened",
                resource: vec![],
                scope: named_scope("x"),
                record: LogRecord {
                    attributes: vec![
                        int_attr("retries", 3),
                        double_attr("elapsed", 2.0),
                        map_attr(
                            "http",
                            vec![
                                str_attr("method", "GET"),
                                map_attr("headers", vec![str_attr("host", "example.com")]),
                            ],
                        ),
                        attr(
                            "tags",
                            any_value::Value::ArrayValue(ArrayValue {
                                values: vec![
                                    AnyValue {
                                        value: Some(any_value::Value::StringValue("a".into())),
                                    },
                                    AnyValue {
                                        value: Some(any_value::Value::IntValue(2)),
                                    },
                                    AnyValue {
                                        value: Some(any_value::Value::KvlistValue(KeyValueList {
                                            values: vec![map_attr("x", vec![int_attr("y", 1)])],
                                        })),
                                    },
                                ],
                            }),
                        ),
                        attr("blob", any_value::Value::BytesValue(vec![0, 1, 2, 250])),
                    ],
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": NOW_MS,
                    "status": "info",
                    "blob": "AAEC+g==",
                    "elapsed": 2,
                    "http.headers.host": "example.com",
                    "http.method": "GET",
                    "otel.scope.name": "x",
                    "retries": 3,
                    "tags": ["a", 2, {"x.y": 1}],
                }),
            },
            Case {
                name: "resource attributes are strings; reserved names never replace an otel.* value; service.* and telemetry.sdk.* are skipped",
                resource: vec![
                    int_attr("count", 3),
                    double_attr("ratio", 2.0),
                    str_attr("hostname", "res-host"),
                    str_attr("service", "svc"),
                    str_attr("service.name", "func-app"),
                    str_attr("telemetry.sdk.name", "opentelemetry"),
                ],
                scope: named_scope("x"),
                record: LogRecord {
                    time_unix_nano: 1_700_000_000_123_456_789,
                    attributes: vec![
                        str_attr("service", "rec-svc"),
                        str_attr("timestamp", "rec-ts"),
                    ],
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": 1_700_000_000_123_i64,
                    "status": "info",
                    "count": "3",
                    "otel.hostname": "res-host",
                    "otel.scope.name": "x",
                    "otel.service": "svc",
                    "otel.timestamp": "1700000000123456789",
                    "ratio": "2",
                }),
            },
            Case {
                name: "a message that is itself JSON stays a string inside the nested message",
                resource: vec![],
                scope: named_scope("x"),
                record: LogRecord {
                    body: body(r#"{"x":1}"#),
                    ..Default::default()
                },
                want: json!({
                    "message": r#"{"x":1}"#,
                    "timestamp": NOW_MS,
                    "status": "info",
                    "otel.scope.name": "x",
                }),
            },
            Case {
                name: "observed time is used when the record has no time",
                resource: vec![],
                scope: named_scope("x"),
                record: LogRecord {
                    observed_time_unix_nano: 1_700_000_001_999_999_999,
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": 1_700_000_001_999_i64,
                    "status": "info",
                    "otel.scope.name": "x",
                    "otel.timestamp": "1700000001999999999",
                }),
            },
            Case {
                name: "ddtags is the typed field and the event name is kept",
                resource: vec![],
                scope: named_scope("x"),
                record: LogRecord {
                    event_name: "my.event".into(),
                    attributes: vec![str_attr("ddtags", "env:prod,team:x")],
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": NOW_MS,
                    "status": "info",
                    "ddtags": "env:prod,team:x",
                    "otel.event_name": "my.event",
                    "otel.scope.name": "x",
                }),
            },
            Case {
                name: "scope version and attributes are kept",
                resource: vec![],
                scope: InstrumentationScope {
                    name: "S".into(),
                    version: "1.2".into(),
                    attributes: vec![str_attr("scope.attr", "v")],
                    ..Default::default()
                },
                record: LogRecord::default(),
                want: json!({
                    "message": "",
                    "timestamp": NOW_MS,
                    "status": "info",
                    "otel.scope.name": "S",
                    "otel.scope.version": "1.2",
                    "scope.attr": "v",
                }),
            },
            Case {
                name: "a status attribute beats severity text and number",
                resource: vec![],
                scope: named_scope("x"),
                record: LogRecord {
                    severity_number: 17,
                    severity_text: "Error".into(),
                    attributes: vec![str_attr("status", "WARN")],
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": NOW_MS,
                    "status": "WARN",
                    "otel.scope.name": "x",
                    "otel.severity_number": "17",
                    "otel.severity_text": "Error",
                }),
            },
            Case {
                name: "host results are not statuses: severity text is used",
                resource: vec![],
                scope: named_scope("x"),
                record: LogRecord {
                    severity_number: 9,
                    severity_text: "Information".into(),
                    attributes: vec![str_attr("status", "Succeeded")],
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": NOW_MS,
                    "status": "Information",
                    "otel.scope.name": "x",
                    "otel.severity_number": "9",
                    "otel.severity_text": "Information",
                }),
            },
            Case {
                name: "a failed host result falls back to the severity number when there is no text",
                resource: vec![],
                scope: named_scope("x"),
                record: LogRecord {
                    severity_number: 17,
                    attributes: vec![str_attr("Status", "failed")],
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": NOW_MS,
                    "status": "error",
                    "otel.scope.name": "x",
                    "otel.severity_number": "17",
                }),
            },
            Case {
                name: "maps nested past the depth limit become a JSON string",
                resource: vec![],
                scope: named_scope("x"),
                record: LogRecord {
                    attributes: vec![
                        (1..=9)
                            .rev()
                            .fold(map_attr("l10", vec![str_attr("leaf", "x")]), |inner, i| {
                                map_attr(&format!("l{i}"), vec![inner])
                            }),
                    ],
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": NOW_MS,
                    "status": "info",
                    "l1.l2.l3.l4.l5.l6.l7.l8.l9.l10": "{\"leaf\":\"x\"}",
                    "otel.scope.name": "x",
                }),
            },
            Case {
                name: "missing values become empty strings",
                resource: vec![KeyValue {
                    key: "res_empty".into(),
                    value: None,
                    ..Default::default()
                }],
                scope: named_scope("x"),
                record: LogRecord {
                    attributes: vec![KeyValue {
                        key: "empty".into(),
                        value: None,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": NOW_MS,
                    "status": "info",
                    "empty": "",
                    "otel.scope.name": "x",
                    "res_empty": "",
                }),
            },
            Case {
                name: "all-zero trace and span ids are ignored",
                resource: vec![],
                scope: named_scope("x"),
                record: LogRecord {
                    trace_id: vec![0; 16],
                    span_id: vec![0; 8],
                    ..Default::default()
                },
                want: json!({
                    "message": "",
                    "timestamp": NOW_MS,
                    "status": "info",
                    "otel.scope.name": "x",
                }),
            },
        ];
        for case in cases {
            let entries = translate(
                &request(case.resource, case.scope, case.record),
                NOW_MS,
                &BaseFields::default(),
            );
            assert_eq!(entries.len(), 1, "{}", case.name);
            assert_eq!(flat(&entries[0]), case.want, "{}", case.name);
        }
    }

    #[test]
    fn translate_gives_each_record_its_resource_and_scope() {
        let record = |text: &str| LogRecord {
            body: body(text),
            ..Default::default()
        };
        let scope = |name: &str, log_records: Vec<LogRecord>| ScopeLogs {
            scope: Some(InstrumentationScope {
                name: name.into(),
                ..Default::default()
            }),
            log_records,
            ..Default::default()
        };
        let request = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: vec![str_attr("r", "1")],
                    ..Default::default()
                }),
                scope_logs: vec![
                    scope("S1", vec![record("a")]),
                    scope("S2", vec![record("b"), record("c")]),
                ],
                ..Default::default()
            }],
        };
        let got: Vec<(Value, Value, Value)> = translate(&request, NOW_MS, &BaseFields::default())
            .iter()
            .map(|e| {
                let e = flat(e);
                (
                    e["message"].clone(),
                    e["r"].clone(),
                    e["otel.scope.name"].clone(),
                )
            })
            .collect();
        let want = vec![
            (json!("a"), json!("1"), json!("S1")),
            (json!("b"), json!("1"), json!("S2")),
            (json!("c"), json!("1"), json!("S2")),
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn translate_puts_the_status_in_the_message() {
        let record = LogRecord {
            body: body("plain"),
            ..Default::default()
        };
        let request = request(vec![], InstrumentationScope::default(), record);
        let entries = translate(&request, NOW_MS, &BaseFields::default());
        let inner: Value = serde_json::from_str(&entries[0].message).expect("nested message");
        assert_eq!(inner, json!({"message": "plain", "status": "info"}));
        assert_eq!(entries[0].status.as_deref(), Some("info"));
    }

    #[test]
    fn base_fields_tags_with_table() {
        let tags = |t: &str| BaseFields {
            tags: Some(t.into()),
            ..Default::default()
        };
        // (base, the entry's own ddtags, expected ddtags)
        let cases = [
            (tags("a:1,b:2"), None, Some("a:1,b:2")),
            (tags("a:1,b:2"), Some(""), Some("a:1,b:2")),
            (tags("a:1,b:2"), Some("c:3"), Some("a:1,b:2,c:3")),
            (BaseFields::default(), Some("c:3"), Some("c:3")),
            (BaseFields::default(), None, None),
        ];
        for (base, own, expected) in cases {
            assert_eq!(
                base.tags_with(own.map(String::from)).as_deref(),
                expected,
                "base {:?}, own {own:?}",
                base.tags
            );
        }
    }

    #[test]
    fn base_fields_source_table() {
        let base = BaseFields {
            source: Some("azurefunction".into()),
            app_source: Some("python".into()),
            ..Default::default()
        };
        let no_app_source = BaseFields {
            app_source: None,
            ..base.clone()
        };
        // (base, scope, expected source)
        let cases = [
            (&base, CONSOLE_SCOPE, "python"),
            (&base, "Function.hello.User", "python"),
            (&base, "Function.hello", "azurefunction"),
            (&base, "Host.Startup", "azurefunction"),
            (&base, "", "azurefunction"),
            (&no_app_source, CONSOLE_SCOPE, "azurefunction"),
        ];
        for (base, scope, expected) in cases {
            assert_eq!(
                base.source_for(scope).as_deref(),
                Some(expected),
                "scope {scope:?}, app_source {:?}",
                base.app_source
            );
        }
    }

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
