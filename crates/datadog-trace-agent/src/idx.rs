// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Converts a processed [`pb::TracerPayload`] into the intake's string-indexed `idx` format,
//! a port of the Go agent's `ConvertToIdx` (pkg/trace/api/converter.go, serverless-init 1.13.0).
//!
//! Go converts at receive time and processes the idx payload; here the pipeline still works on
//! `pb` spans and converts once, at flush. The `_dd.convertedv1` debug attribute Go adds for
//! v0.7 and JSON payloads is not added (Go's main path, v0.4/v0.5 msgpack, has none).

use libdd_trace_protobuf::pb::{self, idx};
use std::collections::HashMap;

/// Meta keys that become span fields instead of attributes.
const PROMOTED: [&str; 4] = ["env", "version", "component", "span.kind"];
/// `sampler.PriorityNone`.
const PRIORITY_NONE: i32 = i8::MIN as i32;

/// Strings of one idx payload. Index 0 is always the empty string.
struct StringTable {
    refs: HashMap<String, u32>,
    strings: Vec<String>,
}

impl StringTable {
    fn new() -> Self {
        StringTable {
            refs: HashMap::from([(String::new(), 0)]),
            strings: vec![String::new()],
        }
    }

    fn add(&mut self, s: &str) -> u32 {
        if let Some(&r) = self.refs.get(s) {
            return r;
        }
        let r = self.strings.len() as u32;
        self.strings.push(s.to_string());
        self.refs.insert(s.to_string(), r);
        r
    }
}

/// Fields the spans of one chunk promote to the chunk (Go's `SpanConvertedFields`): the first
/// non-empty value wins.
struct SpanPromoted {
    priority: i32,
    env: u32,
    hostname: u32,
    app_version: u32,
    git_commit_sha: u32,
    sampling_mechanism: u32,
    apm_mode: u32,
    origin: u32,
}

/// Fields the chunks promote to the payload (Go's `ChunkConvertedFields`): the last non-empty
/// value wins.
#[derive(Default)]
struct ChunkPromoted {
    env: u32,
    hostname: u32,
    app_version: u32,
    git_commit_sha: u32,
    apm_mode: u32,
}

fn str_value(r: u32) -> idx::AnyValue {
    idx::AnyValue {
        value: Some(idx::any_value::Value::StringValueRef(r)),
    }
}

fn string_attrs(m: &HashMap<String, String>, t: &mut StringTable) -> HashMap<u32, idx::AnyValue> {
    m.iter()
        .map(|(k, v)| (t.add(k), str_value(t.add(v))))
        .collect()
}

/// Parses a `_dd.p.dm` decision maker ("-4" → 4).
fn decision_maker(dm: &str) -> Option<u32> {
    dm.strip_prefix('-').unwrap_or(dm).parse().ok()
}

fn span_kind(kind: &str) -> idx::SpanKind {
    match kind {
        "server" => idx::SpanKind::Server,
        "client" => idx::SpanKind::Client,
        "producer" => idx::SpanKind::Producer,
        "consumer" => idx::SpanKind::Consumer,
        // The OTel spec says the default is internal.
        _ => idx::SpanKind::Internal,
    }
}

fn trace_id_bytes(upper: u64, lower: u64) -> Vec<u8> {
    let mut b = upper.to_be_bytes().to_vec();
    b.extend_from_slice(&lower.to_be_bytes());
    b
}

fn event_attrs(
    attrs: &HashMap<String, pb::AttributeAnyValue>,
    t: &mut StringTable,
) -> HashMap<u32, idx::AnyValue> {
    use idx::any_value::Value;
    use pb::attribute_any_value::AttributeAnyValueType as Ty;
    let mut out = HashMap::new();
    for (k, v) in attrs {
        let value = match Ty::try_from(v.r#type) {
            Ok(Ty::StringValue) => Value::StringValueRef(t.add(&v.string_value)),
            Ok(Ty::BoolValue) => Value::BoolValue(v.bool_value),
            Ok(Ty::IntValue) => Value::IntValue(v.int_value),
            Ok(Ty::DoubleValue) => Value::DoubleValue(v.double_value),
            Ok(Ty::ArrayValue) => Value::ArrayValue(idx::ArrayValue {
                values: v
                    .array_value
                    .iter()
                    .flat_map(|a| a.values.iter())
                    .filter_map(|e| array_value(e, t))
                    .collect(),
            }),
            Err(_) => continue,
        };
        out.insert(t.add(k), idx::AnyValue { value: Some(value) });
    }
    out
}

fn array_value(v: &pb::AttributeArrayValue, t: &mut StringTable) -> Option<idx::AnyValue> {
    use idx::any_value::Value;
    use pb::attribute_array_value::AttributeArrayValueType as Ty;
    let value = match Ty::try_from(v.r#type).ok()? {
        Ty::StringValue => Value::StringValueRef(t.add(&v.string_value)),
        Ty::BoolValue => Value::BoolValue(v.bool_value),
        Ty::IntValue => Value::IntValue(v.int_value),
        Ty::DoubleValue => Value::DoubleValue(v.double_value),
    };
    Some(idx::AnyValue { value: Some(value) })
}

fn convert_span(
    span: &pb::Span,
    t: &mut StringTable,
    promoted: &mut SpanPromoted,
    root_priority: &mut Option<i32>,
) -> idx::Span {
    use idx::any_value::Value;
    let mut attributes = HashMap::new();
    for (k, v) in &span.meta {
        if !PROMOTED.contains(&k.as_str()) {
            attributes.insert(t.add(k), str_value(t.add(v)));
        }
    }
    if let Some(p) = span.metrics.get("_sampling_priority_v1") {
        promoted.priority = *p as i32;
    }
    for (k, v) in &span.metrics {
        if !PROMOTED.contains(&k.as_str()) {
            attributes.insert(
                t.add(k),
                idx::AnyValue {
                    value: Some(Value::DoubleValue(*v)),
                },
            );
        }
    }
    for (k, v) in &span.meta_struct {
        if !PROMOTED.contains(&k.as_str()) {
            attributes.insert(
                t.add(k),
                idx::AnyValue {
                    value: Some(Value::BytesValue(v.clone())),
                },
            );
        }
    }
    // The root span (parent 0) owns the chunk's priority once seen.
    if span.parent_id == 0 && promoted.priority != PRIORITY_NONE {
        *root_priority = Some(promoted.priority);
    } else if let Some(p) = *root_priority {
        promoted.priority = p;
    }

    let meta = |k: &str| span.meta.get(k).map(String::as_str).unwrap_or("");
    let first = |slot: &mut u32, t: &mut StringTable, v: &str| {
        if !v.is_empty() && *slot == 0 {
            *slot = t.add(v);
        }
    };
    let env_ref = if meta("env").is_empty() {
        0
    } else {
        t.add(meta("env"))
    };
    let version_ref = if meta("version").is_empty() {
        0
    } else {
        t.add(meta("version"))
    };
    if promoted.env == 0 {
        promoted.env = env_ref;
    }
    if promoted.app_version == 0 {
        promoted.app_version = version_ref;
    }
    first(&mut promoted.hostname, t, meta("_dd.hostname"));
    first(&mut promoted.git_commit_sha, t, meta("_dd.git.commit.sha"));
    if promoted.sampling_mechanism == 0
        && let Some(m) = decision_maker(meta("_dd.p.dm"))
    {
        promoted.sampling_mechanism = m;
    }
    first(&mut promoted.apm_mode, t, meta("_dd.apm_mode"));
    first(&mut promoted.origin, t, meta("_dd.origin"));

    idx::Span {
        service_ref: t.add(&span.service),
        name_ref: t.add(&span.name),
        resource_ref: t.add(&span.resource),
        type_ref: t.add(&span.r#type),
        span_id: span.span_id,
        parent_id: span.parent_id,
        start: span.start as u64,
        duration: span.duration as u64,
        error: span.error > 0,
        attributes,
        env_ref,
        version_ref,
        component_ref: t.add(meta("component")),
        kind: span_kind(meta("span.kind")) as i32,
        links: span
            .span_links
            .iter()
            .map(|l| idx::SpanLink {
                trace_id: trace_id_bytes(l.trace_id_high, l.trace_id),
                span_id: l.span_id,
                attributes: string_attrs(&l.attributes, t),
                tracestate_ref: t.add(&l.tracestate),
                flags: l.flags,
            })
            .collect(),
        events: span
            .span_events
            .iter()
            .map(|e| idx::SpanEvent {
                time: e.time_unix_nano,
                name_ref: t.add(&e.name),
                attributes: event_attrs(&e.attributes, t),
            })
            .collect(),
    }
}

fn convert_chunk(
    chunk: &pb::TraceChunk,
    t: &mut StringTable,
    chunk_promoted: &mut ChunkPromoted,
) -> Option<idx::TraceChunk> {
    let first = chunk.spans.first()?;
    // Go logs and keeps 0 when `_dd.p.tid` is not valid hex.
    let upper = first
        .meta
        .get("_dd.p.tid")
        .and_then(|h| u64::from_str_radix(h, 16).ok())
        .unwrap_or(0);
    let attributes = string_attrs(&chunk.tags, t);
    let mut promoted = SpanPromoted {
        priority: PRIORITY_NONE,
        env: 0,
        hostname: 0,
        app_version: 0,
        git_commit_sha: 0,
        sampling_mechanism: 0,
        apm_mode: 0,
        origin: 0,
    };
    let mut root_priority = None;
    let spans = chunk
        .spans
        .iter()
        .map(|s| convert_span(s, t, &mut promoted, &mut root_priority))
        .collect();

    let mut origin_ref = t.add(&chunk.origin);
    if promoted.origin != 0 {
        origin_ref = promoted.origin;
    }
    for (slot, v) in [
        (&mut chunk_promoted.apm_mode, promoted.apm_mode),
        (&mut chunk_promoted.env, promoted.env),
        (&mut chunk_promoted.hostname, promoted.hostname),
        (&mut chunk_promoted.app_version, promoted.app_version),
        (&mut chunk_promoted.git_commit_sha, promoted.git_commit_sha),
    ] {
        if v != 0 {
            *slot = v;
        }
    }
    let mut priority = promoted.priority;
    if chunk.priority != PRIORITY_NONE && priority == PRIORITY_NONE {
        priority = chunk.priority;
    }
    let mut sampling_mechanism = promoted.sampling_mechanism;
    if sampling_mechanism == 0
        && let Some(m) = chunk.tags.get("_dd.p.dm").and_then(|dm| decision_maker(dm))
    {
        sampling_mechanism = m;
    }
    Some(idx::TraceChunk {
        priority,
        origin_ref,
        attributes,
        spans,
        dropped_trace: chunk.dropped_trace,
        trace_id: trace_id_bytes(upper, first.trace_id),
        sampling_mechanism,
    })
}

/// Go's `ConvertToIdx`: one idx payload per tracer payload. Chunks with no spans are dropped.
pub fn convert(payload: &pb::TracerPayload) -> idx::TracerPayload {
    convert_with_origin(payload, None)
}

/// [`convert`], then every chunk's origin set to `origin` when given, as Go's `_dd.origin`
/// global tag does after the receiver's conversion (overriding a promoted span origin).
pub fn convert_with_origin(
    payload: &pb::TracerPayload,
    origin: Option<&str>,
) -> idx::TracerPayload {
    let mut t = StringTable::new();
    let mut attributes = string_attrs(&payload.tags, &mut t);
    let mut chunk_promoted = ChunkPromoted::default();
    let mut chunks: Vec<idx::TraceChunk> = payload
        .chunks
        .iter()
        .filter_map(|c| convert_chunk(c, &mut t, &mut chunk_promoted))
        .collect();
    if let Some(origin) = origin {
        let r = t.add(origin);
        for c in &mut chunks {
            c.origin_ref = r;
        }
    }
    let or = |r: u32, fallback: u32| if r == 0 { fallback } else { r };
    let env_ref = or(t.add(&payload.env), chunk_promoted.env);
    let hostname_ref = or(t.add(&payload.hostname), chunk_promoted.hostname);
    let app_version_ref = or(t.add(&payload.app_version), chunk_promoted.app_version);
    if chunk_promoted.git_commit_sha != 0 {
        attributes.insert(
            t.add("_dd.git.commit.sha"),
            str_value(chunk_promoted.git_commit_sha),
        );
    }
    if chunk_promoted.apm_mode != 0 {
        attributes.insert(t.add("_dd.apm_mode"), str_value(chunk_promoted.apm_mode));
    }
    idx::TracerPayload {
        container_id_ref: t.add(&payload.container_id),
        language_name_ref: t.add(&payload.language_name),
        language_version_ref: t.add(&payload.language_version),
        tracer_version_ref: t.add(&payload.tracer_version),
        runtime_id_ref: t.add(&payload.runtime_id),
        env_ref,
        hostname_ref,
        app_version_ref,
        attributes,
        chunks,
        container_debug: None,
        strings: t.strings,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn s(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn span(id: u64, parent: u64, meta: &[(&str, &str)], metrics: &[(&str, f64)]) -> pb::Span {
        pb::Span {
            service: "svc".into(),
            name: "op".into(),
            resource: "res".into(),
            trace_id: 7,
            span_id: id,
            parent_id: parent,
            meta: s(meta),
            metrics: metrics.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            ..Default::default()
        }
    }

    fn payload(chunks: Vec<pb::TraceChunk>) -> pb::TracerPayload {
        pb::TracerPayload {
            env: String::new(),
            chunks,
            ..Default::default()
        }
    }

    fn chunk(spans: Vec<pb::Span>) -> pb::TraceChunk {
        pb::TraceChunk {
            priority: PRIORITY_NONE,
            spans,
            ..Default::default()
        }
    }

    fn str_of(p: &idx::TracerPayload, r: u32) -> &str {
        &p.strings[r as usize]
    }

    fn attr(p: &idx::TracerPayload, a: &HashMap<u32, idx::AnyValue>, k: &str) -> Option<String> {
        a.iter()
            .find(|(kr, _)| str_of(p, **kr) == k)
            .map(|(_, v)| match &v.value {
                Some(idx::any_value::Value::StringValueRef(r)) => str_of(p, *r).to_string(),
                Some(idx::any_value::Value::DoubleValue(d)) => d.to_string(),
                other => format!("{other:?}"),
            })
    }

    /// One case per decision in Go's ConvertToIdx (converter_test.go names in comments).
    #[test]
    fn convert_cases() {
        struct Case {
            name: &'static str,
            input: pb::TracerPayload,
            check: fn(&idx::TracerPayload) -> bool,
        }
        let cases = vec![
            Case {
                // TestConvertToIdx_PromotedFields
                name: "promoted meta become span fields, not attributes",
                input: payload(vec![chunk(vec![span(
                    1,
                    0,
                    &[
                        ("env", "e"),
                        ("version", "v"),
                        ("component", "c"),
                        ("span.kind", "server"),
                        ("k", "x"),
                    ],
                    &[],
                )])]),
                check: |p| {
                    let sp = &p.chunks[0].spans[0];
                    str_of(p, sp.env_ref) == "e"
                        && str_of(p, sp.version_ref) == "v"
                        && str_of(p, sp.component_ref) == "c"
                        && sp.kind == idx::SpanKind::Server as i32
                        && sp.attributes.len() == 1
                        && attr(p, &sp.attributes, "k").as_deref() == Some("x")
                        && str_of(p, p.env_ref) == "e"
                        && str_of(p, p.app_version_ref) == "v"
                },
            },
            Case {
                // TestConvertToIdx_KindFieldMatchesOTELSpec
                name: "unknown or missing span.kind is internal",
                input: payload(vec![chunk(vec![span(
                    1,
                    0,
                    &[("span.kind", "weird")],
                    &[],
                )])]),
                check: |p| p.chunks[0].spans[0].kind == idx::SpanKind::Internal as i32,
            },
            Case {
                // TestConvertToIdx_SpanMetricsConverted
                name: "metrics are doubles, sampling priority stays an attribute",
                input: payload(vec![chunk(vec![span(
                    1,
                    0,
                    &[],
                    &[("_sampling_priority_v1", 2.0), ("m", 1.5)],
                )])]),
                check: |p| {
                    let c = &p.chunks[0];
                    c.priority == 2
                        && attr(p, &c.spans[0].attributes, "m").as_deref() == Some("1.5")
                        && attr(p, &c.spans[0].attributes, "_sampling_priority_v1").as_deref()
                            == Some("2")
                },
            },
            Case {
                // TestConvertToIdx_RootSpanSamplingPriorityNotOverwrittenByChild
                name: "root span priority wins over a child's",
                input: payload(vec![chunk(vec![
                    span(1, 0, &[], &[("_sampling_priority_v1", 1.0)]),
                    span(2, 1, &[], &[("_sampling_priority_v1", 2.0)]),
                ])]),
                check: |p| p.chunks[0].priority == 1,
            },
            Case {
                // TestConvertToIdx_ChunkPriorityUsedWhenSpanHasNone
                name: "chunk priority used when no span has one",
                input: payload(vec![pb::TraceChunk {
                    priority: 1,
                    spans: vec![span(1, 0, &[], &[])],
                    ..Default::default()
                }]),
                check: |p| p.chunks[0].priority == 1,
            },
            Case {
                name: "no priority anywhere is PriorityNone",
                input: payload(vec![chunk(vec![span(1, 0, &[], &[])])]),
                check: |p| p.chunks[0].priority == PRIORITY_NONE,
            },
            Case {
                // TestConvertToIdx_DecisionMakerFieldSetsSamplingMechanism
                name: "first non-zero decision maker sets the sampling mechanism",
                input: payload(vec![chunk(vec![
                    span(1, 0, &[("_dd.p.dm", "-0")], &[]),
                    span(2, 1, &[("_dd.p.dm", "-4")], &[]),
                    span(3, 1, &[("_dd.p.dm", "-3")], &[]),
                ])]),
                check: |p| p.chunks[0].sampling_mechanism == 4,
            },
            Case {
                name: "chunk _dd.p.dm tag is the fallback",
                input: payload(vec![pb::TraceChunk {
                    priority: PRIORITY_NONE,
                    tags: s(&[("_dd.p.dm", "-5")]),
                    spans: vec![span(1, 0, &[], &[])],
                    ..Default::default()
                }]),
                check: |p| {
                    p.chunks[0].sampling_mechanism == 5
                        && attr(p, &p.chunks[0].attributes, "_dd.p.dm").as_deref() == Some("-5")
                },
            },
            Case {
                name: "128-bit trace ID from _dd.p.tid; span origin overrides the chunk's",
                input: payload(vec![pb::TraceChunk {
                    priority: PRIORITY_NONE,
                    origin: "chunk".into(),
                    spans: vec![span(
                        1,
                        0,
                        &[("_dd.p.tid", "00000000000000ff"), ("_dd.origin", "span")],
                        &[],
                    )],
                    ..Default::default()
                }]),
                check: |p| {
                    let c = &p.chunks[0];
                    c.trace_id == trace_id_bytes(0xff, 7) && str_of(p, c.origin_ref) == "span"
                },
            },
            Case {
                name: "chunk origin kept when no span has one; bad _dd.p.tid gives upper 0",
                input: payload(vec![pb::TraceChunk {
                    priority: PRIORITY_NONE,
                    origin: "chunk".into(),
                    spans: vec![span(1, 0, &[("_dd.p.tid", "zz")], &[])],
                    ..Default::default()
                }]),
                check: |p| {
                    let c = &p.chunks[0];
                    c.trace_id == trace_id_bytes(0, 7) && str_of(p, c.origin_ref) == "chunk"
                },
            },
            Case {
                // TestConvertToIdx_EmptySpansChunksSkipped
                name: "chunks with no spans are dropped",
                input: payload(vec![chunk(vec![]), chunk(vec![span(1, 0, &[], &[])])]),
                check: |p| p.chunks.len() == 1,
            },
            Case {
                // TestConvertToIdx_EnvFieldPromoted / HostnameFieldPromoted
                name: "payload env and hostname win over promoted ones",
                input: pb::TracerPayload {
                    env: "payload-env".into(),
                    chunks: vec![chunk(vec![span(
                        1,
                        0,
                        &[("env", "span-env"), ("_dd.hostname", "h")],
                        &[],
                    )])],
                    ..Default::default()
                },
                check: |p| {
                    str_of(p, p.env_ref) == "payload-env" && str_of(p, p.hostname_ref) == "h"
                },
            },
            Case {
                name: "git commit sha and apm mode become payload attributes",
                input: payload(vec![chunk(vec![span(
                    1,
                    0,
                    &[("_dd.git.commit.sha", "abc"), ("_dd.apm_mode", "edge")],
                    &[],
                )])]),
                check: |p| {
                    attr(p, &p.attributes, "_dd.git.commit.sha").as_deref() == Some("abc")
                        && attr(p, &p.attributes, "_dd.apm_mode").as_deref() == Some("edge")
                },
            },
            Case {
                name: "error is a bool, empty string is ref 0",
                input: payload(vec![chunk(vec![pb::Span {
                    error: 1,
                    ..span(1, 0, &[], &[])
                }])]),
                check: |p| {
                    p.chunks[0].spans[0].error
                        && p.strings[0].is_empty()
                        && p.chunks[0].spans[0].type_ref == 0
                },
            },
        ];
        for c in cases {
            assert!((c.check)(&convert(&c.input)), "case failed: {}", c.name);
        }
    }

    #[test]
    fn origin_override_beats_promoted_span_origin() {
        let mut c = chunk(vec![span(1, 0, &[("_dd.origin", "tracer")], &[])]);
        c.origin = "chunk".into();
        let p = payload(vec![c]);
        for (origin, want) in [(None, "tracer"), (Some("containerapp"), "containerapp")] {
            let got = convert_with_origin(&p, origin);
            assert_eq!(str_of(&got, got.chunks[0].origin_ref), want, "{origin:?}");
        }
    }
}
