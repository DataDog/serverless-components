// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTLP logs receiver.
//!
//! This module maps OTLP log records to Datadog intake entries.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use serde_json::{Map, Value};
use tracing::debug;

use crate::intake_entry::IntakeEntry;

const OTEL_TRACE_ID: &str = "otel.trace_id";
const OTEL_SPAN_ID: &str = "otel.span_id";
const OTEL_SEVERITY_NUMBER: &str = "otel.severity_number";
const OTEL_SEVERITY_TEXT: &str = "otel.severity_text";
const OTEL_TIMESTAMP: &str = "otel.timestamp";
const OTEL_SCOPE_NAME: &str = "otel.scope.name";
const OTEL_SCOPE_VERSION: &str = "otel.scope.version";
const OTEL_EVENT_NAME: &str = "otel.event_name";
const DD_TRACE_ID: &str = "dd.trace_id";
const DD_SPAN_ID: &str = "dd.span_id";

/// Nested maps deeper than this are kept as a JSON string
const MAX_FLATTEN_DEPTH: usize = 10;

/// Attribute names that would duplicate a typed IntakeEntry field when flattened into the JSON object.
const RESERVED_KEYS: [&str; 7] = [
    "message",
    "timestamp",
    "hostname",
    "service",
    "ddsource",
    "ddtags",
    "status",
];

/// An attribute whose value is missing.
static EMPTY_VALUE: AnyValue = AnyValue { value: None };

fn value_of(kv: &KeyValue) -> &AnyValue {
    kv.value.as_ref().unwrap_or(&EMPTY_VALUE)
}

/// Converts the severity number to a log level
/// https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/logs/data-model.md#field-severitynumber
/// This is not exactly Datadog log levels, but derived from range name from above link
/// See https://docs.datadoghq.com/logs/log_configuration/processors/log_status_remapper/ for details on how it maps to Datadog levels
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

/// Plain decimal for 1e-6 <= |f| < 1e21, otherwise `e` notation with a signed exponent (1e21, 1.5e-7).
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

/// Converts an OTLP AnyValue to a JSON value, if possible.
/// https://pkg.go.dev/go.opentelemetry.io/collector/pdata/pcommon#ByteSlice.AsRaw
fn as_raw(value: &AnyValue) -> Value {
    match value.value.as_ref() {
        None | Some(any_value::Value::StringValueStrindex(_)) => Value::Null,
        Some(any_value::Value::StringValue(s)) => Value::String(s.clone()),
        Some(any_value::Value::BoolValue(b)) => Value::Bool(*b),
        Some(any_value::Value::IntValue(i)) => Value::from(*i),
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

/// Converts an AnyValue to a String, if possible.
/// https://pkg.go.dev/go.opentelemetry.io/collector/pdata/pcommon#Value.AsString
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

/// Maps become dotted keys (`a.b`), arrays stay arrays, and values that are not a string, int, bool or double
/// (bytes, maps past the depth limit) become strings.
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Converts hex text to N bytes.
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

/// The last 8 bytes, big-endian: the 64-bit id Datadog uses.
fn low_u64(bytes: &[u8]) -> u64 {
    let start = bytes.len().saturating_sub(8);
    bytes[start..]
        .iter()
        .fold(0, |acc, b| (acc << 8) | u64::from(*b))
}

/// Maps one log record to a Datadog entry.
fn transform(
    record: &LogRecord,
    resource_attrs: &[KeyValue],
    scope: Option<&InstrumentationScope>,
    now_ms: i64,
) -> IntakeEntry {
    let mut attrs = Map::new();
    let mut message = String::new();
    let mut status = String::new();
    let mut ddtags = None;

    for kv in &record.attributes {
        let value = value_of(kv);
        match kv.key.to_lowercase().as_str() {
            "msg" | "message" | "log" => message = as_string(value),
            "status" | "severity" | "level" | "syslog.severity" => status = as_string(value),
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
        let value = value_of(kv);
        match kv.key.as_str() {
            "hostname" | "service" => {
                attrs.insert(format!("otel.{}", kv.key), as_string(value).into());
            }
            _ => {
                attrs.insert(kv.key.clone(), as_string(value).into());
            }
        }
    }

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

    IntakeEntry {
        message,
        timestamp,
        hostname: None,
        service: None,
        ddsource: None,
        ddtags,
        status: Some(status),
        attributes: attrs,
    }
}

/// Maps every log record in the request.
pub fn translate(request: &ExportLogsServiceRequest, now_ms: i64) -> Vec<IntakeEntry> {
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
                ));
            }
        }
    }
    entries
}
