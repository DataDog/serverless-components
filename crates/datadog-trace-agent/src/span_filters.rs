// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Go trace-agent decisions that drop spans or whole chunks: serverless-init's internal-span
//! filter, `apm_config.ignore_resources`, and dropping chunks the samplers did not keep.

use std::collections::HashMap;

use libdd_trace_protobuf::pb;
use libdd_trace_utils::trace_utils;
use regex::Regex;
use tracing::{debug, error};

use crate::receiver::ChunkFields;

const AGENT_URL_PREFIX: &str = "http://127.0.0.1:8124";
const STATSD_URL_PREFIX: &str = "http://127.0.0.1:8125";
const DNS_NON_ROUTABLE_PREFIX: &str = "0.0.0.0";
const DNS_LOCALHOST_PREFIX: &str = "127.0.0.1";

/// `sampler.PriorityNone`: the tracer set no priority.
const PRIORITY_NONE: i32 = i8::MIN as i32;
/// Set on the root span by error rescue when the errors sampler keeps the chunk.
const ERRORS_SR_METRIC_KEY: &str = "_dd.errors_sr";

/// Go serverless `filterSpan`: spans of the agent's own traffic (HTTP or TCP to 127.0.0.1:8124
/// or :8125, DNS to 0.0.0.0 or 127.0.0.1). Prefix matches, as in Go.
pub fn is_internal_span(meta: &HashMap<String, String>) -> bool {
    let internal_url =
        |url: &str| url.starts_with(AGENT_URL_PREFIX) || url.starts_with(STATSD_URL_PREFIX);
    if meta.get("http.url").is_some_and(|u| internal_url(u)) {
        return true;
    }
    if let (Some(host), Some(port)) = (meta.get("tcp.remote.host"), meta.get("tcp.remote.port"))
        && internal_url(&format!("http://{host}:{port}"))
    {
        return true;
    }
    meta.get("dns.address").is_some_and(|a| {
        a.starts_with(DNS_NON_ROUTABLE_PREFIX) || a.starts_with(DNS_LOCALHOST_PREFIX)
    })
}

/// Removes internal spans before processing, like Go's `DiscardSpan`, then traces left with no
/// spans (and their v0.7 chunk fields, kept aligned).
pub fn discard_internal_spans(
    traces: &mut Vec<Vec<pb::Span>>,
    chunk_fields: &mut Option<Vec<ChunkFields>>,
) {
    for trace in traces.iter_mut() {
        trace.retain(|s| {
            let internal = is_internal_span(&s.meta);
            if internal {
                debug!("Dropping agent-internal span {}", s.span_id);
            }
            !internal
        });
    }
    let keep: Vec<bool> = traces.iter().map(|t| !t.is_empty()).collect();
    if let Some(fields) = chunk_fields {
        let mut i = 0;
        fields.retain(|_| {
            let k = keep.get(i).copied().unwrap_or(true);
            i += 1;
            k
        });
    }
    traces.retain(|t| !t.is_empty());
}

/// Go's `Blacklister` for `apm_config.ignore_resources`: traces whose root resource matches any
/// pattern (unanchored) are dropped. Invalid patterns are logged and skipped.
#[derive(Debug, Default, Clone)]
pub struct IgnoreResources(Vec<Regex>);

impl IgnoreResources {
    /// Parses `DD_APM_IGNORE_RESOURCES`: comma-separated values, CSV quoting allowed.
    pub fn from_env_value(raw: &str) -> Self {
        IgnoreResources(
            split_csv(raw)
                .into_iter()
                .filter(|p| !p.is_empty())
                .filter_map(|p| {
                    Regex::new(&p)
                        .inspect_err(|e| error!("Invalid resource filter {p:?}: {e}"))
                        .ok()
                })
                .collect(),
        )
    }

    pub fn allows(&self, resource: &str) -> bool {
        !self.0.iter().any(|r| r.is_match(resource))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Drops the chunks whose root resource is ignored.
    pub fn retain_allowed(&self, chunks: &mut Vec<pb::TraceChunk>) {
        if self.is_empty() {
            return;
        }
        chunks.retain(|c| {
            let Ok(root) = trace_utils::get_root_span_index(&c.spans) else {
                return true;
            };
            let allowed = self.allows(&c.spans[root].resource);
            if !allowed {
                debug!(
                    "Trace rejected by ignore resources rules: {}",
                    c.spans[root].resource
                );
            }
            allowed
        });
    }
}

/// Go's `splitCSVString(s, ',')`: one CSV record, double quotes group commas.
fn split_csv(raw: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut quoted = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                if let Some(s) = out.last_mut() {
                    s.push('"');
                }
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(String::new()),
            c => {
                if let Some(s) = out.last_mut() {
                    s.push(c);
                }
            }
        }
    }
    out
}

/// Whether the samplers drop the chunk: a tracer priority of 0 or below (Go's priority sampler
/// keeps only positive priorities), unless error rescue kept it. Chunks with no priority go to
/// Go's no-priority sampler, whose 10 TPS target is not modeled: they are kept.
pub fn sampled_out(chunk: &pb::TraceChunk) -> bool {
    if chunk.priority == PRIORITY_NONE || chunk.priority > 0 {
        return false;
    }
    let rescued = trace_utils::get_root_span_index(&chunk.spans)
        .ok()
        .is_some_and(|i| chunk.spans[i].metrics.contains_key(ERRORS_SR_METRIC_KEY));
    !rescued
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn discard_keeps_chunk_fields_aligned() {
        let span = |id, m: &[(&str, &str)]| pb::Span {
            span_id: id,
            meta: meta(m),
            ..Default::default()
        };
        let mut traces = vec![
            vec![span(1, &[("dns.address", "127.0.0.1")])],
            vec![
                span(2, &[]),
                span(3, &[("http.url", "http://127.0.0.1:8125/")]),
            ],
        ];
        let mut fields = Some(vec![
            ChunkFields {
                origin: "a".into(),
                ..Default::default()
            },
            ChunkFields {
                origin: "b".into(),
                ..Default::default()
            },
        ]);
        discard_internal_spans(&mut traces, &mut fields);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].iter().map(|s| s.span_id).collect::<Vec<_>>(), [2]);
        let fields = fields.unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].origin, "b");
    }

    #[test]
    fn ignore_resources() {
        // (DD_APM_IGNORE_RESOURCES, resource) -> allowed
        let cases = [
            ("", "anything", true),
            ("parity-ignored", "parity-ignored", false),
            ("parity-ignored", "GET parity-ignored/x", false),
            ("^GET /health$,ping", "GET /health", false),
            ("^GET /health$,ping", "GET /healthz", true),
            ("^GET /health$,ping", "ping", false),
            (r#""a{1,2}b",c"#, "aab", false),
            ("(", "(", true),
        ];
        for (raw, resource, want) in cases {
            assert_eq!(
                IgnoreResources::from_env_value(raw).allows(resource),
                want,
                "{raw:?} {resource:?}"
            );
        }
    }

    #[test]
    fn sampled_out_cases() {
        let chunk = |priority, errors_sr: bool| {
            let mut span = pb::Span {
                span_id: 1,
                ..Default::default()
            };
            if errors_sr {
                span.metrics.insert(ERRORS_SR_METRIC_KEY.into(), 1.0);
            }
            pb::TraceChunk {
                priority,
                spans: vec![span],
                ..Default::default()
            }
        };
        // (priority, rescued) -> dropped
        let cases = [
            (PRIORITY_NONE, false, false),
            (-1, false, true),
            (0, false, true),
            (0, true, false),
            (1, false, false),
            (2, false, false),
        ];
        for (p, rescued, want) in cases {
            assert_eq!(sampled_out(&chunk(p, rescued)), want, "{p} {rescued}");
        }
    }
}
