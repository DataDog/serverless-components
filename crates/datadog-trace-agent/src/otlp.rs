// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTLP/HTTP traces, a port of the Go trace agent's OTLP receiver (`pkg/trace/api/otlp.go`,
//! `receiveResourceSpansV2`) and span conversion (`pkg/trace/transform`, operation and resource
//! name logic V2) at serverless-init 1.13.0. Not ported: span events and links, `_sample_rate`
//! from the W3C tracestate, container tags, the OTLP probabilistic sampler (rate 100%).
//!
//! Like Go's embedded collector handing spans to the trace agent, the server converts each
//! request and posts the chunks to the local trace receiver as a v0.7 payload.

use std::collections::HashMap;
use std::net::SocketAddr;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use libdd_trace_normalization::normalize_utils::{
    normalize_name, normalize_service, normalize_tag_value,
};
use libdd_trace_protobuf::pb;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{
    AnyValue, InstrumentationScope, KeyValue, any_value::Value,
};
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, Span};
use prost::Message;
use serde::Serialize;
use tracing::{debug, error};

/// Go's `DefaultOTLPServiceName`.
const DEFAULT_SERVICE: &str = "otlpresourcenoservicename";
const MAX_RESOURCE_LEN: usize = 5000;
const STATUS_ERROR: i32 = 2;
const PRIORITY_KEY: &str = "_sampling_priority_v1";
/// Go's OTLP receiver names the tracer `otlp-<telemetry.sdk.version>`; the flusher sends these
/// payloads in Go's legacy format.
pub const TRACER_VERSION_PREFIX: &str = "otlp-";

// Go's semantic registry (pkg/trace/semantics/mappings.json): attribute keys per concept, in
// precedence order. Each key is looked up in the span's attributes, then the resource's.
const SERVICE_NAME: &[&str] = &["service.name"];
const SERVICE_VERSION: &[&str] = &["service.version"];
const DEPLOYMENT_ENV: &[&str] = &["deployment.environment.name", "deployment.environment"];
const OPERATION_NAME: &[&str] = &["operation.name"];
const RESOURCE_NAME: &[&str] = &["resource.name"];
const SPAN_TYPE: &[&str] = &["span.type"];
const HTTP_METHOD: &[&str] = &["http.request.method", "http.method"];
const HTTP_ROUTE: &[&str] = &["http.route"];
const HTTP_STATUS_CODE: &[&str] = &["http.status_code", "http.response.status_code"];
const URL_TEMPLATE: &[&str] = &["url.template"];
const DB_SYSTEM: &[&str] = &["db.system", "db.system.name"];
const DB_STATEMENT: &[&str] = &["db.statement", "db.query.text"];
const DB_NAMESPACE: &[&str] = &["db.namespace"];
const MESSAGING_SYSTEM: &[&str] = &["messaging.system"];
const MESSAGING_OPERATION: &[&str] = &["messaging.operation"];
const MESSAGING_DEST: &[&str] = &["messaging.destination", "messaging.destination.name"];
const RPC_SYSTEM: &[&str] = &["rpc.system"];
const RPC_METHOD: &[&str] = &["rpc.method"];
const RPC_SERVICE: &[&str] = &["rpc.service"];
const FAAS_INVOKED_PROVIDER: &[&str] = &["faas.invoked_provider"];
const FAAS_INVOKED_NAME: &[&str] = &["faas.invoked_name"];
const FAAS_TRIGGER: &[&str] = &["faas.trigger"];
const GRAPHQL_OPERATION_TYPE: &[&str] = &["graphql.operation.type"];
const GRAPHQL_OPERATION_NAME: &[&str] = &["graphql.operation.name"];
const NETWORK_PROTOCOL_NAME: &[&str] = &["network.protocol.name"];
const GRPC_STATUS_CODE: &[&str] = &[
    "rpc.grpc.status_code",
    "grpc.code",
    "rpc.grpc.status.code",
    "grpc.status.code",
    "rpc.response.status_code",
];

/// Go's `attributes.HTTPMappings`: OTel HTTP attribute keys renamed to Datadog's.
const HTTP_MAPPINGS: [(&str, &str); 11] = [
    ("client.address", "http.client_ip"),
    ("http.response.body.size", "http.response.content_length"),
    ("http.response.status_code", "http.status_code"),
    ("http.request.body.size", "http.request.content_length"),
    ("http.request.header.referrer", "http.referrer"),
    ("http.request.method", "http.method"),
    ("http.route", "http.route"),
    ("network.protocol.version", "http.version"),
    ("server.address", "http.server_name"),
    ("url.full", "http.url"),
    ("user_agent.original", "http.useragent"),
];

/// Go's `attributes.DBTypes`: `db.system` values with their own span type; others are `db`.
const DB_TYPES: [(&str, &str); 7] = [
    ("cassandra", "cassandra"),
    ("redis", "redis"),
    ("memcached", "memcached"),
    ("mongodb", "mongodb"),
    ("elasticsearch", "elasticsearch"),
    ("opensearch", "opensearch"),
    ("hive", "db"),
];
const SQL_DB_SYSTEMS: [&str; 48] = [
    "other_sql",
    "mssql",
    "microsoft.sql_server",
    "mysql",
    "oracle",
    "oracle.db",
    "db2",
    "ibm.db2",
    "postgresql",
    "redshift",
    "aws.redshift",
    "cloudscape",
    "hsqldb",
    "maxdb",
    "sap.maxdb",
    "ingres",
    "actian.ingres",
    "firstsql",
    "edb",
    "cache",
    "intersystems.cache",
    "firebird",
    "firebirdsql",
    "derby",
    "informix",
    "ibm.informix",
    "mariadb",
    "sqlite",
    "sybase",
    "teradata",
    "vertica",
    "h2",
    "h2database",
    "coldfusion",
    "cockroachdb",
    "progress",
    "hanadb",
    "sap.hana",
    "adabas",
    "softwareag.adabas",
    "filemaker",
    "instantdb",
    "interbase",
    "netezza",
    "ibm.netezza",
    "pervasive",
    "pointbase",
    "clickhouse",
];

/// Decodes an OTLP/HTTP export request, JSON or protobuf.
pub fn decode_request(body: &[u8], json: bool) -> anyhow::Result<ExportTraceServiceRequest> {
    Ok(if json {
        serde_json::from_slice(body)?
    } else {
        ExportTraceServiceRequest::decode(body)?
    })
}

/// One trace of an OTLP payload, as Go's `createChunks` builds it.
#[derive(Debug, Serialize)]
pub struct Chunk {
    pub priority: i32,
    pub tags: HashMap<String, String>,
    pub spans: Vec<pb::Span>,
}

/// A resource's spans, ready for the trace receiver.
#[derive(Debug)]
pub struct Payload {
    pub lang: String,
    pub tracer_version: String,
    pub chunks: Vec<Chunk>,
}

/// Go's `receiveResourceSpansV2`: spans grouped by trace ID (in arrival order), each chunk
/// kept with the tracer's priority (decision maker -4 or the tracer's own) or, with none,
/// priority 1 and decision maker -9 (the OTLP sampler at 100%).
pub fn convert_resource_spans(rs: &ResourceSpans) -> Payload {
    let res: &[KeyValue] = rs.resource.as_ref().map_or(&[], |r| &r.attributes);
    let mut order: Vec<u64> = Vec::new();
    let mut traces: HashMap<u64, Vec<pb::Span>> = HashMap::new();
    let mut priorities: HashMap<u64, f64> = HashMap::new();
    for ss in &rs.scope_spans {
        for span in &ss.spans {
            let dd = convert_span(span, res, ss.scope.as_ref());
            let tid = dd.trace_id;
            if let Some(p) = dd.metrics.get(PRIORITY_KEY) {
                priorities.insert(tid, *p);
            }
            traces
                .entry(tid)
                .or_insert_with(|| {
                    order.push(tid);
                    Vec::new()
                })
                .push(dd);
        }
    }
    let chunks = order
        .into_iter()
        .filter_map(|tid| {
            let mut spans = traces.remove(&tid)?;
            let (priority, dm) = match priorities.get(&tid) {
                Some(p) => {
                    let dm = spans
                        .iter()
                        .find_map(|s| s.meta.get("_dd.p.dm").filter(|v| !v.is_empty()).cloned())
                        .unwrap_or_else(|| "-4".to_string());
                    (*p as i32, dm)
                }
                None => (1, "-9".to_string()),
            };
            if priority > 0 && priority <= i8::MAX as i32 {
                spans[0].meta.insert("_dd.p.dm".to_string(), dm);
            }
            Some(Chunk {
                priority,
                tags: HashMap::from([("_dd.otlp_sr".to_string(), "1.00".to_string())]),
                spans,
            })
        })
        .collect();
    Payload {
        lang: string_attr(res, "telemetry.sdk.language").unwrap_or_default(),
        tracer_version: format!(
            "{TRACER_VERSION_PREFIX}{}",
            string_attr(res, "telemetry.sdk.version").unwrap_or_default()
        ),
        chunks,
    }
}

/// Go's `OtelSpanToDDSpan` (minimal conversion, then the full one).
pub fn convert_span(
    span: &Span,
    res: &[KeyValue],
    scope: Option<&InstrumentationScope>,
) -> pb::Span {
    let a = Attrs {
        span: &span.attributes,
        res,
    };
    let kind = span.kind;
    let mut dd = pb::Span {
        trace_id: low_u64(&span.trace_id),
        span_id: low_u64(&span.span_id),
        parent_id: low_u64(&span.parent_span_id),
        start: span.start_time_unix_nano as i64,
        duration: span.end_time_unix_nano as i64 - span.start_time_unix_nano as i64,
        ..Default::default()
    };
    let status = span.status.clone().unwrap_or_default();

    // Minimal conversion: the fields stats need.
    let mut service = a.lookup(SERVICE_NAME, false);
    if service.is_empty() {
        service = DEFAULT_SERVICE.to_string();
    }
    normalize_service(&mut service);
    dd.service = service;
    if status.code == STATUS_ERROR {
        dd.error = 1;
    }
    let mut name = operation_name(&a, kind);
    normalize_name(&mut name);
    dd.name = name;
    dd.resource = resource_name(&a, kind, &span.name);
    dd.r#type = span_type(&a, kind);
    dd.meta.insert("span.kind".into(), kind_name(kind).into());
    if let Some(code) = a.status_code() {
        dd.metrics.insert("http.status_code".into(), code as f64);
    }
    let grpc = a.lookup(GRPC_STATUS_CODE, false);
    if !grpc.is_empty() {
        dd.meta.insert("rpc.grpc.status_code".into(), grpc);
    }
    if a.int_or_double("_dd.measured") == Some(1.0) {
        dd.metrics.insert("_dd.measured".into(), 1.0);
    }
    if !span.trace_state.is_empty() {
        dd.meta
            .insert("w3c.tracestate".into(), span.trace_state.clone());
    }

    // Full conversion: every attribute, span ones first.
    for kv in &span.attributes {
        let Some(v) = kv.value.as_ref().and_then(|v| v.value.as_ref()) else {
            continue;
        };
        match v {
            Value::DoubleValue(d) => map_metric(&mut dd, &kv.key, *d),
            Value::IntValue(i) => map_metric(&mut dd, &kv.key, *i as f64),
            other => map_meta(&mut dd, &kv.key, &as_string(other)),
        }
    }
    dd.meta.insert("otel.trace_id".into(), hex(&span.trace_id));
    if !dd.meta.contains_key("version") {
        let version = a.lookup(SERVICE_VERSION, true);
        if !version.is_empty() {
            dd.meta.insert("version".into(), version);
        }
    }
    if span.events.iter().any(|e| e.name == "exception") {
        dd.meta
            .insert("_dd.span_events.has_exception".into(), "true".into());
    }
    if let Some(scope) = scope {
        for (keys, v) in [
            (["otel.scope.name", "otel.library.name"], &scope.name),
            (
                ["otel.scope.version", "otel.library.version"],
                &scope.version,
            ),
        ] {
            if !v.is_empty() {
                for k in keys {
                    dd.meta.insert(k.into(), v.clone());
                }
            }
        }
    }
    dd.meta
        .insert("otel.status_code".into(), status_name(status.code).into());
    if !status.message.is_empty() {
        dd.meta
            .insert("otel.status_description".into(), status.message.clone());
    }
    if ["error.msg", "error.type", "error.stack"]
        .iter()
        .any(|k| !dd.meta.contains_key(*k))
    {
        dd.error = status_to_error(status.code, &status.message, &mut dd.meta);
    }
    if !dd.meta.contains_key("env") {
        let env = a.lookup(DEPLOYMENT_ENV, true);
        if !env.is_empty() {
            dd.meta.insert("env".into(), env);
        }
    }
    for kv in res {
        if mapped_key(&kv.key).is_some_and(|k| dd.metrics.contains_key(&k)) {
            continue;
        }
        if let Some(v) = kv.value.as_ref().and_then(|v| v.value.as_ref()) {
            map_meta(&mut dd, &kv.key, &as_string(v));
        }
    }
    if let Some(scope) = scope {
        for kv in &scope.attributes {
            if let Some(v) = kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                dd.meta.insert(kv.key.clone(), as_string(v));
            }
        }
    }
    if !dd.meta.contains_key("db.name") {
        let ns = a.lookup(DB_NAMESPACE, false);
        if !ns.is_empty() {
            dd.meta.insert("db.name".into(), ns);
        }
    }
    dd
}

/// Go's `OTelSpanAccessor` over span then resource attributes.
struct Attrs<'a> {
    span: &'a [KeyValue],
    res: &'a [KeyValue],
}

impl Attrs<'_> {
    /// The first string-typed value for the keys, span before resource for each key.
    fn lookup(&self, keys: &[&str], normalize: bool) -> String {
        for k in keys {
            if let Some(v) = string_attr(self.span, k).or_else(|| string_attr(self.res, k)) {
                let mut v = v;
                if normalize {
                    normalize_tag_value(&mut v);
                }
                return v;
            }
        }
        String::new()
    }

    fn status_code(&self) -> Option<i64> {
        HTTP_STATUS_CODE.iter().find_map(|k| {
            [self.span, self.res]
                .iter()
                .find_map(|attrs| match attr(attrs, k)? {
                    Value::IntValue(i) => Some(*i),
                    Value::StringValue(s) => s.parse().ok(),
                    _ => None,
                })
        })
    }

    fn int_or_double(&self, key: &str) -> Option<f64> {
        [self.span, self.res]
            .iter()
            .find_map(|attrs| match attr(attrs, key)? {
                Value::IntValue(i) => Some(*i as f64),
                Value::DoubleValue(d) => Some(*d),
                _ => None,
            })
    }
}

fn attr<'a>(attrs: &'a [KeyValue], key: &str) -> Option<&'a Value> {
    attrs
        .iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value.as_ref())
        .and_then(|v| v.value.as_ref())
}

fn string_attr(attrs: &[KeyValue], key: &str) -> Option<String> {
    match attr(attrs, key)? {
        Value::StringValue(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// Go's `getOTelOperationNameV2`.
fn operation_name(a: &Attrs, kind: i32) -> String {
    let op = a.lookup(OPERATION_NAME, true);
    if !op.is_empty() {
        return op;
    }
    let (client, server) = (kind == 3, kind == 2);
    if !a.lookup(HTTP_METHOD, false).is_empty() {
        if server {
            return "http.server.request".into();
        }
        if client {
            return "http.client.request".into();
        }
    }
    let db = a.lookup(DB_SYSTEM, true);
    if !db.is_empty() && client {
        return format!("{db}.query");
    }
    let (system, op) = (
        a.lookup(MESSAGING_SYSTEM, true),
        a.lookup(MESSAGING_OPERATION, true),
    );
    if !system.is_empty() && !op.is_empty() && (2..=5).contains(&kind) {
        return format!("{system}.{op}");
    }
    let rpc = a.lookup(RPC_SYSTEM, true);
    if rpc == "aws-api" && client {
        let svc = a.lookup(RPC_SERVICE, true);
        return if svc.is_empty() {
            "aws.client.request".into()
        } else {
            format!("aws.{svc}.request")
        };
    }
    if !rpc.is_empty() && client {
        return format!("{rpc}.client.request");
    }
    if !rpc.is_empty() && server {
        return format!("{rpc}.server.request");
    }
    let (provider, invoked) = (
        a.lookup(FAAS_INVOKED_PROVIDER, true),
        a.lookup(FAAS_INVOKED_NAME, true),
    );
    if !provider.is_empty() && !invoked.is_empty() && client {
        return format!("{provider}.{invoked}.invoke");
    }
    let trigger = a.lookup(FAAS_TRIGGER, true);
    if !trigger.is_empty() && server {
        return format!("{trigger}.invoke");
    }
    if !a.lookup(GRAPHQL_OPERATION_TYPE, true).is_empty() {
        return "graphql.server.request".into();
    }
    let protocol = a.lookup(NETWORK_PROTOCOL_NAME, true);
    let prefix = |p: &str| {
        if protocol.is_empty() {
            p.to_string()
        } else {
            format!("{protocol}.{p}")
        }
    };
    match kind {
        2 => prefix("server.request"),
        3 => prefix("client.request"),
        4 => "Producer".into(),
        5 => "Consumer".into(),
        _ => "Internal".into(),
    }
}

/// Go's `getOTelResourceV2`, truncated to 5000 bytes.
fn resource_name(a: &Attrs, kind: i32, span_name: &str) -> String {
    let joined = |first: String, second: String| {
        if second.is_empty() {
            first
        } else {
            format!("{first} {second}")
        }
    };
    let mut res = a.lookup(RESOURCE_NAME, false);
    if res.is_empty() {
        let method = a.lookup(HTTP_METHOD, false);
        let messaging = a.lookup(MESSAGING_OPERATION, false);
        let rpc = a.lookup(RPC_METHOD, false);
        let graphql = a.lookup(GRAPHQL_OPERATION_TYPE, false);
        let statement = a.lookup(DB_STATEMENT, false);
        res = if !method.is_empty() {
            let method = if method == "_OTHER" {
                "HTTP".to_string()
            } else {
                method
            };
            match kind {
                3 => joined(method, a.lookup(URL_TEMPLATE, false)),
                2 => joined(method, a.lookup(HTTP_ROUTE, false)),
                _ => method,
            }
        } else if !messaging.is_empty() {
            joined(messaging, a.lookup(MESSAGING_DEST, false))
        } else if !rpc.is_empty() {
            joined(rpc, a.lookup(RPC_SERVICE, false))
        } else if !graphql.is_empty() {
            joined(graphql, a.lookup(GRAPHQL_OPERATION_NAME, false))
        } else if !a.lookup(DB_SYSTEM, false).is_empty() && !statement.is_empty() {
            statement
        } else {
            span_name.to_string()
        };
    }
    if res.len() > MAX_RESOURCE_LEN {
        let mut end = MAX_RESOURCE_LEN;
        while !res.is_char_boundary(end) {
            end -= 1;
        }
        res.truncate(end);
    }
    res
}

/// Go's `GetOTelSpanTypeWithAccessor`.
fn span_type(a: &Attrs, kind: i32) -> String {
    let typ = a.lookup(SPAN_TYPE, false);
    if !typ.is_empty() {
        return typ;
    }
    match kind {
        2 => "web".into(),
        3 => {
            let db = a.lookup(DB_SYSTEM, true);
            if db.is_empty() {
                "http".into()
            } else if SQL_DB_SYSTEMS.contains(&db.as_str()) {
                "sql".into()
            } else {
                DB_TYPES
                    .iter()
                    .find(|(k, _)| *k == db)
                    .map_or("db", |(_, t)| t)
                    .into()
            }
        }
        _ => "custom".into(),
    }
}

fn kind_name(kind: i32) -> &'static str {
    match kind {
        1 => "internal",
        2 => "server",
        3 => "client",
        4 => "producer",
        5 => "consumer",
        _ => "unspecified",
    }
}

fn status_name(code: i32) -> &'static str {
    match code {
        1 => "Ok",
        2 => "Error",
        _ => "Unset",
    }
}

/// Go's `status2Error`: 1 for an error status, with `error.msg` from the status message or
/// the HTTP status code when missing.
fn status_to_error(code: i32, message: &str, meta: &mut HashMap<String, String>) -> i32 {
    if code != STATUS_ERROR {
        return 0;
    }
    if !meta.contains_key("error.msg") {
        if !message.is_empty() {
            meta.insert("error.msg".into(), message.to_string());
        } else if let Some(http) = HTTP_STATUS_CODE.iter().find_map(|k| meta.get(*k).cloned()) {
            let text = http
                .parse::<u16>()
                .ok()
                .and_then(|c| StatusCode::from_u16(c).ok())
                .and_then(|c| c.canonical_reason());
            let msg = match text {
                Some(t) => format!("{http} {t}"),
                None => http,
            };
            meta.insert("error.msg".into(), msg);
        }
    }
    1
}

/// Go's `GetDDKeyForOTLPAttribute`: the Datadog key, or `None` for the Datadog APM convention
/// keys, which are handled on their own.
fn mapped_key(k: &str) -> Option<String> {
    if let Some((_, v)) = HTTP_MAPPINGS.iter().find(|(o, _)| *o == k) {
        return Some(v.to_string());
    }
    if let Some(rest) = k.strip_prefix("http.request.header.") {
        return Some(format!("http.request.headers.{rest}"));
    }
    match k {
        "service.name" | "operation.name" | "resource.name" | "span.type" => None,
        _ => Some(k.to_string()),
    }
}

/// Go's `conditionallyMapOTLPAttributeToMeta`.
fn map_meta(dd: &mut pb::Span, k: &str, v: &str) {
    let Some(key) = mapped_key(k) else {
        return;
    };
    if dd.meta.get(&key).is_some_and(|v| !v.is_empty()) {
        return;
    }
    if key == "analytics.event" {
        if let Some(b) = go_parse_bool(v) {
            dd.metrics
                .entry("_dd1.sr.eausr".into())
                .or_insert(if b { 1.0 } else { 0.0 });
        }
        return;
    }
    dd.meta.insert(key, v.to_string());
}

/// Go's `conditionallyMapOTLPAttributeToMetric`.
fn map_metric(dd: &mut pb::Span, k: &str, v: f64) {
    let Some(key) = mapped_key(k) else {
        return;
    };
    let key = if key == "sampling.priority" {
        PRIORITY_KEY.to_string()
    } else {
        key
    };
    dd.metrics.entry(key).or_insert(v);
}

fn go_parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

/// pdata's `Value.AsString`.
fn as_string(v: &Value) -> String {
    match v {
        Value::StringValue(s) => s.clone(),
        Value::BoolValue(b) => b.to_string(),
        Value::IntValue(i) => i.to_string(),
        Value::DoubleValue(d) => format_float(*d),
        Value::BytesValue(b) => base64_std(b),
        Value::ArrayValue(a) => {
            serde_json::Value::Array(a.values.iter().map(to_json).collect()).to_string()
        }
        Value::KvlistValue(kv) => kvlist_json(&kv.values).to_string(),
        Value::StringValueStrindex(_) => String::new(),
    }
}

fn to_json(v: &AnyValue) -> serde_json::Value {
    match v.value.as_ref() {
        None => serde_json::Value::Null,
        Some(Value::StringValue(s)) => s.clone().into(),
        Some(Value::BoolValue(b)) => (*b).into(),
        Some(Value::IntValue(i)) => (*i).into(),
        Some(Value::DoubleValue(d)) => (*d).into(),
        Some(Value::BytesValue(b)) => base64_std(b).into(),
        Some(Value::ArrayValue(a)) => {
            serde_json::Value::Array(a.values.iter().map(to_json).collect())
        }
        Some(Value::KvlistValue(kv)) => kvlist_json(&kv.values),
        Some(Value::StringValueStrindex(_)) => serde_json::Value::Null,
    }
}

fn kvlist_json(kvs: &[KeyValue]) -> serde_json::Value {
    serde_json::Value::Object(
        kvs.iter()
            .map(|kv| {
                (
                    kv.key.clone(),
                    kv.value.as_ref().map_or(serde_json::Value::Null, to_json),
                )
            })
            .collect(),
    )
}

/// Go's `strconv.FormatFloat(f, 'f', -1, 64)` for the usual values.
fn format_float(d: f64) -> String {
    if d.is_finite() && d == d.trunc() && d.abs() < 1e21 {
        format!("{d:.0}")
    } else {
        d.to_string()
    }
}

fn base64_std(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16
            | (c.get(1).copied().unwrap_or(0) as u32) << 8
            | c.get(2).copied().unwrap_or(0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn low_u64(id: &[u8]) -> u64 {
    if id.len() < 8 {
        return 0;
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&id[id.len() - 8..]);
    u64::from_be_bytes(b)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Serves OTLP/HTTP traces on `endpoint` (`host:port`), forwarding each request's chunks to
/// the trace receiver on `127.0.0.1:<receiver_port>`.
pub async fn serve(endpoint: String, receiver_port: u16) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(&endpoint).await?;
    debug!("OTLP/HTTP receiver listening on {endpoint}");
    let client = reqwest::Client::new();
    let traces_url = format!("http://127.0.0.1:{receiver_port}/v0.7/traces");
    loop {
        let (stream, _): (_, SocketAddr) = listener.accept().await?;
        let client = client.clone();
        let traces_url = traces_url.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req| {
                handle(req, client.clone(), traces_url.clone())
            });
            if let Err(e) = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
            {
                debug!("OTLP/HTTP connection error: {e}");
            }
        });
    }
}

/// Handles one OTLP/HTTP request: `POST /v1/traces` is converted and forwarded to `traces_url`,
/// anything else is a 404. Public so another receiver can serve it on a shared endpoint.
pub async fn handle(
    req: Request<hyper::body::Incoming>,
    client: reqwest::Client,
    traces_url: String,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let reply = |status: StatusCode, content_type: &str, body: &'static [u8]| {
        let mut r = Response::new(Full::new(Bytes::from_static(body)));
        *r.status_mut() = status;
        if let Ok(v) = content_type.parse() {
            r.headers_mut().insert(hyper::header::CONTENT_TYPE, v);
        }
        Ok(r)
    };
    if req.method() != hyper::Method::POST || req.uri().path() != "/v1/traces" {
        return reply(StatusCode::NOT_FOUND, "text/plain", b"404 page not found");
    }
    let json = req
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let body = match req.into_body().collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) => {
            error!("OTLP/HTTP: reading body: {e}");
            return reply(StatusCode::BAD_REQUEST, "text/plain", b"");
        }
    };
    let request = match decode_request(&body, json) {
        Ok(r) => r,
        Err(e) => {
            error!("OTLP/HTTP: decoding traces: {e}");
            return reply(StatusCode::BAD_REQUEST, "text/plain", b"");
        }
    };
    for rs in &request.resource_spans {
        forward(&client, &traces_url, convert_resource_spans(rs)).await;
    }
    if json {
        reply(StatusCode::OK, "application/json", b"{}")
    } else {
        reply(StatusCode::OK, "application/x-protobuf", b"")
    }
}

async fn forward(client: &reqwest::Client, url: &str, payload: Payload) {
    if payload.chunks.is_empty() {
        return;
    }
    #[derive(Serialize)]
    struct V07<'a> {
        chunks: &'a [Chunk],
    }
    let body = match rmp_serde::to_vec_named(&V07 {
        chunks: &payload.chunks,
    }) {
        Ok(b) => b,
        Err(e) => {
            error!("OTLP/HTTP: encoding traces: {e}");
            return;
        }
    };
    let result = client
        .post(url)
        .header("Content-Type", "application/msgpack")
        .header("Datadog-Meta-Lang", payload.lang)
        .header("Datadog-Meta-Tracer-Version", payload.tracer_version)
        .body(body)
        .send()
        .await;
    if let Err(e) = result {
        error!("OTLP/HTTP: forwarding traces to the trace receiver: {e}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const JSON: &str = r#"{"resourceSpans":[{"resource":{"attributes":[
        {"key":"service.name","value":{"stringValue":"parity-otlp"}},
        {"key":"deployment.environment","value":{"stringValue":"Prod"}},
        {"key":"telemetry.sdk.language","value":{"stringValue":"go"}}]},
      "scopeSpans":[{"scope":{"name":"lib"},"spans":[
        {"traceId":"0000000000000000000000000000002a","spanId":"000000000000002a",
         "name":"GET /x","kind":2,"startTimeUnixNano":"1700000000000000000",
         "endTimeUnixNano":"1700000000001000000","attributes":[
           {"key":"http.request.method","value":{"stringValue":"GET"}},
           {"key":"http.route","value":{"stringValue":"/x"}},
           {"key":"http.response.status_code","value":{"stringValue":"500"}}],
         "status":{"code":2}},
        {"traceId":"0000000000000000000000000000002a","spanId":"000000000000002b",
         "parentSpanId":"000000000000002a","name":"q","kind":3,
         "attributes":[{"key":"db.system","value":{"stringValue":"postgresql"}},
           {"key":"db.statement","value":{"stringValue":"SELECT 1"}},
           {"key":"sampling.priority","value":{"intValue":"2"}}]}]}]}]}"#;

    #[test]
    fn converts_like_go() {
        let req = decode_request(JSON.as_bytes(), true).unwrap();
        let p = convert_resource_spans(&req.resource_spans[0]);
        assert_eq!(
            (p.lang.as_str(), p.tracer_version.as_str()),
            ("go", "otlp-")
        );
        assert_eq!(p.chunks.len(), 1);
        let c = &p.chunks[0];
        assert_eq!(c.priority, 2);
        assert_eq!(c.tags["_dd.otlp_sr"], "1.00");
        let (server, db) = (&c.spans[0], &c.spans[1]);
        // (field, got, want)
        let checks = [
            ("service", server.service.as_str(), "parity-otlp"),
            ("name", &server.name, "http.server.request"),
            ("resource", &server.resource, "GET /x"),
            ("type", &server.r#type, "web"),
            ("span.kind", &server.meta["span.kind"], "server"),
            ("http.method", &server.meta["http.method"], "GET"),
            ("env", &server.meta["env"], "prod"),
            (
                "error.msg",
                &server.meta["error.msg"],
                "500 Internal Server Error",
            ),
            (
                "otel.status_code",
                &server.meta["otel.status_code"],
                "Error",
            ),
            ("otel.scope.name", &server.meta["otel.scope.name"], "lib"),
            (
                "otel.trace_id",
                &server.meta["otel.trace_id"],
                "0000000000000000000000000000002a",
            ),
            ("_dd.p.dm", &server.meta["_dd.p.dm"], "-4"),
            ("db name", &db.name, "postgresql.query"),
            ("db resource", &db.resource, "SELECT 1"),
            ("db type", &db.r#type, "sql"),
        ];
        for (field, got, want) in checks {
            assert_eq!(got, want, "{field}");
        }
        assert_eq!(
            (server.trace_id, server.span_id, db.parent_id),
            (42, 42, 42)
        );
        assert_eq!(server.error, 1);
        assert_eq!(server.metrics["http.status_code"], 500.0);
        assert_eq!(server.duration, 1_000_000);
    }

    #[test]
    fn no_priority_is_kept_by_the_otlp_sampler() {
        let span = Span {
            trace_id: vec![0; 16],
            span_id: vec![0, 0, 0, 0, 0, 0, 0, 1],
            ..Default::default()
        };
        let rs = ResourceSpans {
            scope_spans: vec![opentelemetry_proto::tonic::trace::v1::ScopeSpans {
                spans: vec![span],
                ..Default::default()
            }],
            ..Default::default()
        };
        let p = convert_resource_spans(&rs);
        let c = &p.chunks[0];
        assert_eq!(c.priority, 1);
        assert_eq!(c.spans[0].meta["_dd.p.dm"], "-9");
        assert_eq!(c.spans[0].service, DEFAULT_SERVICE);
        assert_eq!(c.spans[0].name, "Internal");
    }

    #[test]
    fn as_string_like_pdata() {
        let cases = [
            (Value::DoubleValue(1.0), "1"),
            (Value::DoubleValue(1.5), "1.5"),
            (Value::BoolValue(true), "true"),
            (Value::BytesValue(b"hi!?".to_vec()), "aGkhPw=="),
        ];
        for (v, want) in cases {
            assert_eq!(as_string(&v), want);
        }
    }
}
