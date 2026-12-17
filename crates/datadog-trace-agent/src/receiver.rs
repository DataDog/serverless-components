// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The trace payload versions the receiver accepts, how each is decoded, and what the agent
//! answers the tracer, as in the Go agent (`pkg/trace/api`).

use std::collections::HashMap;

use bytes::Bytes;
use http_body_util::BodyExt;
use libdd_trace_protobuf::pb;
use libdd_trace_utils::msgpack_decoder;
use libdd_trace_utils::msgpack_encoder;
use libdd_trace_utils::trace_utils;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceVersion {
    V03,
    V04,
    V05,
    V07,
    V10,
}

impl TraceVersion {
    pub fn from_path(path: &str) -> Option<Self> {
        match path {
            "/v0.3/traces" => Some(Self::V03),
            "/v0.4/traces" => Some(Self::V04),
            "/v0.5/traces" => Some(Self::V05),
            "/v0.7/traces" => Some(Self::V07),
            "/v1.0/traces" => Some(Self::V10),
            _ => None,
        }
    }
}

/// What the agent answers a trace request.
#[derive(Clone, Debug, PartialEq)]
pub struct TraceReply {
    pub body: String,
    pub content_type: Option<&'static str>,
    /// The agent's rates version, sent back when the tracer sent its own.
    pub rates_version: Option<String>,
}

/// Go's `replyOK`: `OK\n` for v0.3; otherwise the `rate_by_service` map as JSON (with
/// json.Encoder's newline), or a bare `{}` when the tracer already has `rates_version`.
pub fn trace_reply(
    version: TraceVersion,
    rates: &HashMap<String, f64>,
    rates_version: &str,
    tracer_rates_version: Option<&str>,
) -> TraceReply {
    if version == TraceVersion::V03 {
        return TraceReply {
            body: "OK\n".to_string(),
            content_type: None,
            rates_version: None,
        };
    }
    let tracer_rates_version = tracer_rates_version.filter(|v| !v.is_empty());
    let body = if tracer_rates_version == Some(rates_version) {
        "{}".to_string()
    } else {
        format!("{{\"rate_by_service\":{}}}\n", go_json_rates(rates))
    };
    TraceReply {
        body,
        content_type: Some("application/json"),
        rates_version: tracer_rates_version.map(|_| rates_version.to_string()),
    }
}

/// The rates as Go's encoding/json writes a `map[string]float64`: sorted keys, `1` not `1.0`.
fn go_json_rates(rates: &HashMap<String, f64>) -> String {
    let sorted: std::collections::BTreeMap<_, _> = rates.iter().collect();
    let fields: Vec<String> = sorted
        .into_iter()
        .map(|(k, v)| format!("{}:{v}", serde_json::Value::from(k.as_str())))
        .collect();
    format!("{{{}}}", fields.join(","))
}

/// Chunk fields a v0.7 payload carries itself, applied after the chunks are built.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ChunkFields {
    pub priority: i32,
    pub origin: String,
    pub tags: HashMap<String, String>,
    pub dropped_trace: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct V07Chunk {
    #[serde(flatten)]
    fields: ChunkFields,
    spans: Vec<pb::Span>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct V07Payload {
    chunks: Vec<V07Chunk>,
}

pub struct Decoded {
    pub body_size: usize,
    pub traces: Vec<Vec<pb::Span>>,
    /// Set for v0.7, one per trace.
    pub chunk_fields: Option<Vec<ChunkFields>>,
}

/// Decodes a trace request body: v0.3 and v0.4 share the msgpack format, v0.5 has a string
/// table, v0.7 is a msgpack TracerPayload, and v1.0 the idx format (decoded through a v0.4
/// re-encoding).
pub async fn decode<B>(version: TraceVersion, body: B) -> anyhow::Result<Decoded>
where
    B: http_body::Body + Send,
    B::Data: Send,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let (body_size, traces, chunk_fields) = match version {
        TraceVersion::V03 | TraceVersion::V04 => {
            let (size, traces) = trace_utils::get_traces_from_request_body(body).await?;
            (size, traces, None)
        }
        TraceVersion::V05 => {
            let (size, traces) = trace_utils::get_v05_traces_from_request_body(body).await?;
            (size, traces, None)
        }
        TraceVersion::V07 => {
            let bytes = body.collect().await?.to_bytes();
            let payload: V07Payload = rmp_serde::from_slice(&bytes)?;
            let (fields, traces) = payload
                .chunks
                .into_iter()
                .map(|c| (c.fields, c.spans))
                .unzip();
            (bytes.len(), traces, Some(fields))
        }
        TraceVersion::V10 => {
            let bytes = body.collect().await?.to_bytes();
            let (payload, _) = msgpack_decoder::v1::from_slice(&bytes)
                .map_err(|e| anyhow::anyhow!("decoding v1.0 traces: {e:?}"))?;
            let v04 = msgpack_encoder::v04::to_vec_from_v1(&payload);
            let (_, traces) = trace_utils::get_traces_from_request_body(http_body_util::Full::new(
                Bytes::from(v04),
            ))
            .await?;
            (bytes.len(), traces, None)
        }
    };
    Ok(Decoded {
        body_size,
        traces,
        chunk_fields,
    })
}

/// Puts a v0.7 payload's own chunk fields on the built chunks (same order). Go keeps the
/// tracer's chunk as sent; tags are merged over what processing added.
pub fn apply_chunk_fields(chunks: &mut [pb::TraceChunk], fields: Vec<ChunkFields>) {
    if chunks.len() != fields.len() {
        return;
    }
    for (chunk, f) in chunks.iter_mut().zip(fields) {
        chunk.priority = f.priority;
        if !f.origin.is_empty() {
            chunk.origin = f.origin;
        }
        chunk.tags.extend(f.tags);
        chunk.dropped_trace = f.dropped_trace;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_reply_follows_go() {
        let rates: HashMap<String, f64> = [("service:,env:".to_string(), 1.0)].into();
        let none = HashMap::new();
        struct Case {
            name: &'static str,
            version: TraceVersion,
            has_rates: bool,
            tracer: Option<&'static str>,
            body: &'static str,
            header: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "v0.3 says OK",
                version: TraceVersion::V03,
                has_rates: true,
                tracer: None,
                body: "OK\n",
                header: None,
            },
            Case {
                name: "no rates yet",
                version: TraceVersion::V04,
                has_rates: false,
                tracer: None,
                body: "{\"rate_by_service\":{}}\n",
                header: None,
            },
            Case {
                name: "rates",
                version: TraceVersion::V05,
                has_rates: true,
                tracer: None,
                body: "{\"rate_by_service\":{\"service:,env:\":1}}\n",
                header: None,
            },
            Case {
                name: "tracer has the current rates",
                version: TraceVersion::V07,
                has_rates: true,
                tracer: Some("v1"),
                body: "{}",
                header: Some("v1"),
            },
            Case {
                name: "tracer has old rates",
                version: TraceVersion::V04,
                has_rates: true,
                tracer: Some("v0"),
                body: "{\"rate_by_service\":{\"service:,env:\":1}}\n",
                header: Some("v1"),
            },
        ];
        for c in cases {
            let r = if c.has_rates { &rates } else { &none };
            let got = trace_reply(c.version, r, "v1", c.tracer);
            assert_eq!(got.body, c.body, "{}", c.name);
            assert_eq!(got.rates_version.as_deref(), c.header, "{}", c.name);
        }
    }

    #[tokio::test]
    async fn decodes_v07_chunks() {
        // A Go-style msgpack TracerPayload with one chunk of one span.
        let span = pb::Span {
            service: "svc".into(),
            span_id: 7,
            trace_id: 1,
            ..Default::default()
        };
        #[derive(serde::Serialize)]
        struct Chunk<'a> {
            priority: i32,
            origin: &'a str,
            spans: Vec<pb::Span>,
        }
        #[derive(serde::Serialize)]
        struct Payload<'a> {
            language_name: &'a str,
            chunks: Vec<Chunk<'a>>,
        }
        let body = rmp_serde::to_vec_named(&Payload {
            language_name: "go",
            chunks: vec![Chunk {
                priority: 2,
                origin: "lambda",
                spans: vec![span],
            }],
        })
        .unwrap();
        let d = decode(
            TraceVersion::V07,
            http_body_util::Full::new(Bytes::from(body)),
        )
        .await
        .unwrap();
        assert_eq!(d.traces.len(), 1);
        assert_eq!(d.traces[0][0].span_id, 7);
        let f = &d.chunk_fields.unwrap()[0];
        assert_eq!((f.priority, f.origin.as_str()), (2, "lambda"));
    }
}
