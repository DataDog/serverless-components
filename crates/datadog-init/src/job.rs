// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Go's Cloud Run jobs task span (`CloudRunJobs.initJobSpan` and `completeAndSubmitJobSpan`):
//! one `gcp.run.job.task` span covering the whole task, sent through the trace agent at
//! shutdown. The trace agent's span modifier nests the first user trace under it
//! ([`JobSpan`]).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use datadog_trace_agent::trace_processor::{JOB_SPAN_NAME, JobSpan};
use libdd_trace_protobuf::pb;
use tracing::{debug, error};

/// Go's `sampler.PriorityUserKeep`.
const USER_KEEP: i32 = 2;

pub struct Job {
    span: Arc<JobSpan>,
    /// The trace ID used when no user span was seen (Go's random one).
    trace_id: u64,
    start: SystemTime,
    tags: HashMap<String, String>,
}

/// Go's `serverless.trace_enabled` (`DD_TRACE_ENABLED`): true when unset or empty, otherwise
/// whether it parses as a Go bool.
pub fn trace_enabled(raw: Option<&str>) -> bool {
    match raw {
        None | Some("") => true,
        v => crate::metrics::parse_bool(v),
    }
}

impl Job {
    /// Starts the task span now. `tags` are the trace agent's span tags.
    pub fn new(tags: &HashMap<String, String>) -> Job {
        let (trace_id, span_id) = uuid::Uuid::new_v4().as_u64_pair();
        Job {
            span: Arc::new(JobSpan::new(span_id)),
            trace_id,
            start: SystemTime::now(),
            tags: tags.clone(),
        }
    }

    /// The span modifier's reparenting state.
    pub fn modifier(&self) -> Arc<JobSpan> {
        self.span.clone()
    }

    /// The finished span. Service falls back from `service` to `job_name` to `gcp.run.job`;
    /// resource from `job_name` to `gcp.run.job`. `error` is Go's run error text and exit code.
    fn span(&self, end: SystemTime, error: Option<(&str, i32)>) -> pb::Span {
        let tag = |k: &str| self.tags.get(k).filter(|v| !v.is_empty()).cloned();
        let job_name = tag("job_name");
        let mut meta = self.tags.clone();
        let trace_id = match self.span.trace() {
            Some(t) => {
                if let Some(high) = t.high {
                    meta.insert("_dd.p.tid".to_string(), high);
                }
                t.low
            }
            None => self.trace_id,
        };
        let mut is_error = 0;
        if let Some((msg, code)) = error {
            is_error = 1;
            meta.insert("error.msg".to_string(), msg.to_string());
            meta.insert("exit_code".to_string(), code.to_string());
        }
        let nanos = |t: SystemTime| t.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        pb::Span {
            service: tag("service")
                .or(job_name.clone())
                .unwrap_or_else(|| "gcp.run.job".to_string()),
            name: JOB_SPAN_NAME.to_string(),
            resource: job_name.unwrap_or_else(|| "gcp.run.job".to_string()),
            trace_id,
            span_id: self.span.span_id,
            parent_id: 0,
            start: nanos(self.start) as i64,
            duration: end
                .duration_since(self.start)
                .unwrap_or_default()
                .as_nanos() as i64,
            error: is_error,
            meta,
            metrics: HashMap::from([("_dd.measured".to_string(), 1.0)]),
            ..Default::default()
        }
    }

    /// Ends the span and sends it to the trace agent on `port` as a v0.7 chunk with priority
    /// USER_KEEP, like Go's `SubmitSpan` handing it to the agent's `Process`.
    pub async fn submit(&self, port: u16, error: Option<(&str, i32)>) {
        #[derive(serde::Serialize)]
        struct Chunk {
            priority: i32,
            origin: &'static str,
            spans: Vec<pb::Span>,
        }
        #[derive(serde::Serialize)]
        struct Payload {
            chunks: Vec<Chunk>,
        }
        let span = self.span(SystemTime::now(), error);
        debug!(
            "Submitting inferred span: Service={}, Name={}, TraceID={}, SpanID={}, Duration={}ns",
            span.service, span.name, span.trace_id, span.span_id, span.duration
        );
        let body = match rmp_serde::to_vec_named(&Payload {
            chunks: vec![Chunk {
                priority: USER_KEEP,
                origin: "cloudrunjobs",
                spans: vec![span],
            }],
        }) {
            Ok(b) => b,
            Err(e) => {
                error!("datadog-init: job span not encoded: {e}");
                return;
            }
        };
        let sent = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/v0.7/traces"))
            .header("Content-Type", "application/msgpack")
            .timeout(Duration::from_secs(1))
            .body(body)
            .send()
            .await;
        if let Err(e) = sent {
            error!("datadog-init: job span not sent: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn trace_enabled() {
        let cases = [
            (None, true),
            (Some(""), true),
            (Some("false"), false),
            (Some("nope"), false),
            (Some("1"), true),
        ];
        for (raw, want) in cases {
            assert_eq!(super::trace_enabled(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn span_names() {
        // span tags -> (service, resource)
        let cases = [
            (
                tags(&[("service", "svc"), ("job_name", "Job")]),
                ("svc", "Job"),
            ),
            (tags(&[("job_name", "Job")]), ("Job", "Job")),
            (tags(&[]), ("gcp.run.job", "gcp.run.job")),
        ];
        for (t, (service, resource)) in cases {
            let span = Job::new(&t).span(SystemTime::now(), None);
            assert_eq!(
                (span.service.as_str(), span.resource.as_str()),
                (service, resource),
                "{t:?}"
            );
            assert_eq!(span.name, "gcp.run.job.task");
            assert_eq!(span.metrics["_dd.measured"], 1.0);
            assert_eq!((span.error, span.meta.get("exit_code")), (0, None));
        }
    }

    #[test]
    fn span_error_and_adopted_trace() {
        let job = Job::new(&tags(&[("job_name", "Job")]));
        let mut chunk = pb::TraceChunk {
            spans: vec![pb::Span {
                trace_id: 16,
                span_id: 16,
                meta: tags(&[("_dd.p.tid", "00000000000000aa")]),
                ..Default::default()
            }],
            ..Default::default()
        };
        job.modifier().reparent(&mut chunk);
        let span = job.span(SystemTime::now(), Some(("exit status 3", 3)));
        assert_eq!((span.trace_id, span.error), (16, 1));
        assert_eq!(span.meta["_dd.p.tid"], "00000000000000aa");
        assert_eq!(span.meta["error.msg"], "exit status 3");
        assert_eq!(span.meta["exit_code"], "3");
        assert_eq!(chunk.spans[0].parent_id, span.span_id);
    }
}
