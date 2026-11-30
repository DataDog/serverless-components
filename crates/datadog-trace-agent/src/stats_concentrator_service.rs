// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

use crate::config::{Config, resolve_payload_env};
use libdd_library_config::tracer_metadata::TracerMetadata;
use libdd_trace_protobuf::pb::{ClientStatsPayload, TraceChunk};
use libdd_trace_stats::span_concentrator::{CardinalityLimitConfig, SpanConcentrator};
use libdd_trace_utils::trace_utils;
use std::time::{Duration, SystemTime};
use tracing::error;

const GIT_COMMIT_SHA_KEY: &str = "_dd.git.commit.sha";
const S_TO_NS: u64 = 1_000_000_000;
const BUCKET_DURATION_NS: u64 = 10 * S_TO_NS; // 10 seconds
pub const SPAN_KINDS_STATS_COMPUTED: &[&str] = &["server", "client", "producer", "consumer"];

#[derive(Debug, thiserror::Error)]
pub enum StatsError {
    #[error("Failed to send command to concentrator: {0}")]
    SendError(Box<mpsc::error::SendError<ConcentratorCommand>>),
    #[error("Failed to receive response from concentrator: {0}")]
    RecvError(oneshot::error::RecvError),
}

pub enum ConcentratorCommand {
    AddChunk(Box<TraceChunk>, Arc<TracerMetadata>),
    Flush(bool, oneshot::Sender<Vec<ClientStatsPayload>>),
}

/// A cloneable handle to the stats concentrator service, safe to share across async tasks.
#[derive(Clone)]
pub struct StatsConcentratorHandle {
    tx: mpsc::UnboundedSender<ConcentratorCommand>,
}

impl StatsConcentratorHandle {
    #[must_use]
    pub fn new(tx: mpsc::UnboundedSender<ConcentratorCommand>) -> Self {
        Self { tx }
    }

    /// Adds a trace chunk for stats computation.
    pub fn add_chunk(
        &self,
        chunk: TraceChunk,
        metadata: Arc<TracerMetadata>,
    ) -> Result<(), StatsError> {
        self.tx
            .send(ConcentratorCommand::AddChunk(Box::new(chunk), metadata))
            .map_err(|e| StatsError::SendError(Box::new(e)))
    }

    pub async fn flush(&self, force_flush: bool) -> Result<Vec<ClientStatsPayload>, StatsError> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(ConcentratorCommand::Flush(force_flush, response_tx))
            .map_err(|e| StatsError::SendError(Box::new(e)))?;
        response_rx.await.map_err(StatsError::RecvError)
    }
}

/// Wraps `Arc<TracerMetadata>` so it can be used as a `HashMap` key. `TracerMetadata` only derives
/// `PartialEq` upstream in libdatadog, not `Eq` or `Hash`. All fields are `Eq` + `Hash`,
/// so hashing them field by field is consistent with equality.
#[derive(Debug, Clone)]
struct MetadataKey(Arc<TracerMetadata>);

impl PartialEq for MetadataKey {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for MetadataKey {}

impl Hash for MetadataKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let metadata = &*self.0;
        metadata.schema_version.hash(state);
        metadata.runtime_id.hash(state);
        metadata.tracer_language.hash(state);
        metadata.tracer_version.hash(state);
        metadata.hostname.hash(state);
        metadata.service_name.hash(state);
        metadata.service_env.hash(state);
        metadata.service_version.hash(state);
        metadata.process_tags.hash(state);
        metadata.container_id.hash(state);
    }
}

/// Returns the chunk's `_dd.git.commit.sha` from spans.
fn git_commit_sha(chunk: &TraceChunk) -> String {
    let root = trace_utils::get_root_span_index(&chunk.spans).ok();
    root.into_iter()
        .chain((0..chunk.spans.len()).filter(|&i| Some(i) != root))
        .find_map(|i| {
            chunk.spans[i]
                .meta
                .get(GIT_COMMIT_SHA_KEY)
                .filter(|v| !v.is_empty())
        })
        .cloned()
        .unwrap_or_default()
}

pub struct StatsConcentratorService {
    /// One concentrator per unique TracerMetadata and Git commit SHA.
    concentrators: HashMap<(MetadataKey, String), SpanConcentrator>,
    rx: mpsc::UnboundedReceiver<ConcentratorCommand>,
    config: Arc<Config>,
}

impl StatsConcentratorService {
    #[must_use]
    pub fn new(config: Arc<Config>) -> (Self, StatsConcentratorHandle) {
        let (tx, rx) = mpsc::unbounded_channel();
        let handle = StatsConcentratorHandle::new(tx);
        let service = Self {
            concentrators: HashMap::new(),
            rx,
            config,
        };
        (service, handle)
    }

    fn new_span_concentrator(
        peer_tags: Vec<String>,
        additional_metric_tags: Vec<String>,
        additional_metric_tags_cardinality_limit: Option<usize>,
    ) -> SpanConcentrator {
        let override_cardinality_limits =
            additional_metric_tags_cardinality_limit.map(|additional_tags_limit| {
                CardinalityLimitConfig {
                    additional_tags_limit,
                    ..Default::default()
                }
            });
        SpanConcentrator::new(
            Duration::from_nanos(BUCKET_DURATION_NS),
            SystemTime::now(),
            SPAN_KINDS_STATS_COMPUTED
                .iter()
                .map(|s| s.to_string())
                .collect(),
            peer_tags,
            override_cardinality_limits,
            additional_metric_tags,
            // Spans are already obfuscated by the trace processor before they reach the
            // concentrator, so the concentrator's own resource obfuscation stays off.
            None,
        )
    }

    pub async fn run(mut self) {
        while let Some(command) = self.rx.recv().await {
            match command {
                ConcentratorCommand::AddChunk(chunk, metadata) => {
                    // A single tracer may produce payloads with different metadata depending on the
                    // integration. For example, the .NET process integration appends `-command` to
                    // the base service and omits the version. A separate concentrator is kept per
                    // unique metadata and Git commit SHA so that each payload's stats are flushed
                    // with the metadata and SHA from the originating chunk.
                    let config = Arc::clone(&self.config);
                    let sha = if config.agent_stats_git_commit_sha_enabled {
                        git_commit_sha(&chunk)
                    } else {
                        String::new()
                    };
                    let concentrator = self
                        .concentrators
                        .entry((MetadataKey(Arc::clone(&metadata)), sha))
                        .or_insert_with(|| {
                            Self::new_span_concentrator(
                                config.peer_tags.clone(),
                                config.additional_metric_tags.clone(),
                                config.additional_metric_tags_cardinality_limit,
                            )
                        });

                    for span in &chunk.spans {
                        concentrator.add_span(span);
                    }
                }
                ConcentratorCommand::Flush(force_flush, response_tx) => {
                    self.handle_flush(force_flush, response_tx);
                }
            }
        }
    }

    fn handle_flush(
        &mut self,
        force_flush: bool,
        response_tx: oneshot::Sender<Vec<ClientStatsPayload>>,
    ) {
        let payloads = self
            .concentrators
            .iter_mut()
            .filter_map(|((MetadataKey(metadata), git_commit_sha), concentrator)| {
                let flush_result = concentrator.flush(SystemTime::now(), force_flush);
                let stats_buckets = flush_result.unobfuscated_buckets;
                if stats_buckets.is_empty() {
                    return None;
                }
                Some(ClientStatsPayload {
                    // Do not set hostname so the trace stats backend can aggregate stats properly
                    hostname: String::new(),
                    // Prefer env from the tracer payload, fall back to agent config
                    env: resolve_payload_env(
                        metadata.service_env.as_deref().unwrap_or(""),
                        &self.config.env,
                    )
                    .to_string(),
                    version: metadata.service_version.clone().unwrap_or_default(),
                    lang: metadata.tracer_language.clone(),
                    tracer_version: metadata.tracer_version.clone(),
                    // Not set for agent-computed stats; runtime_id identifies tracer-computed payloads
                    runtime_id: String::new(),
                    // Not supported yet
                    sequence: 0,
                    // Not supported yet
                    agent_aggregation: String::new(),
                    service: metadata.service_name.clone().unwrap_or_default(),
                    container_id: metadata.container_id.clone().unwrap_or_default(),
                    // Not supported yet
                    tags: vec![],
                    git_commit_sha: git_commit_sha.clone(),
                    // Not supported yet
                    image_tag: String::new(),
                    stats: stats_buckets,
                    // Not supported yet
                    process_tags: String::new(),
                    // Not supported yet
                    process_tags_hash: 0,
                })
            })
            .collect();
        if let Err(e) = response_tx.send(payloads) {
            error!("Failed to return trace stats: {e:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_helpers::create_tcp_test_config;
    use libdd_trace_protobuf::pb::{Span, TraceChunk};

    fn make_metadata(language: &str, service: &str, version: &str) -> Arc<TracerMetadata> {
        Arc::new(TracerMetadata {
            tracer_language: language.to_string(),
            service_name: Some(service.to_string()),
            service_version: Some(version.to_string()),
            ..Default::default()
        })
    }

    fn empty_chunk() -> TraceChunk {
        TraceChunk {
            spans: vec![],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_unique_metadata_gets_separate_concentrators() {
        let config = Arc::new(create_tcp_test_config(0));
        let (service, handle) = StatsConcentratorService::new(config);
        tokio::spawn(service.run());

        handle
            .add_chunk(
                empty_chunk(),
                make_metadata("python", "my-service", "1.0.0"),
            )
            .unwrap();
        handle
            .add_chunk(
                empty_chunk(),
                make_metadata("python", "my-service", "2.0.0"),
            )
            .unwrap();
        handle
            .add_chunk(
                empty_chunk(),
                make_metadata("nodejs", "my-service", "1.0.0"),
            )
            .unwrap();

        assert!(handle.flush(false).await.is_ok());
    }

    #[tokio::test]
    async fn test_continues_with_same_metadata() {
        let config = Arc::new(create_tcp_test_config(0));
        let (service, handle) = StatsConcentratorService::new(config);
        tokio::spawn(service.run());

        handle
            .add_chunk(
                empty_chunk(),
                make_metadata("python", "my-service", "1.0.0"),
            )
            .unwrap();
        handle
            .add_chunk(
                empty_chunk(),
                make_metadata("python", "my-service", "1.0.0"),
            )
            .unwrap();

        assert!(handle.flush(false).await.is_ok());
    }

    #[test]
    fn test_git_commit_sha_lookup() {
        fn span(span_id: u64, parent_id: u64, sha: Option<&str>) -> Span {
            let meta = sha
                .map(|s| HashMap::from([(GIT_COMMIT_SHA_KEY.to_string(), s.to_string())]))
                .unwrap_or_default();
            Span {
                span_id,
                parent_id,
                meta,
                ..Default::default()
            }
        }
        let cases = [
            ("empty chunk", vec![], ""),
            (
                "no span has sha",
                vec![span(1, 0, None), span(2, 1, None)],
                "",
            ),
            (
                "root wins over other spans",
                vec![span(2, 1, Some("child-sha")), span(1, 0, Some("root-sha"))],
                "root-sha",
            ),
            (
                "first span in chunk is not the root",
                vec![span(2, 1, Some("child-sha")), span(1, 0, None)],
                "child-sha",
            ),
            (
                "empty root value is skipped",
                vec![span(1, 0, Some("")), span(2, 1, Some("child-sha"))],
                "child-sha",
            ),
        ];
        for (name, spans, expected) in cases {
            let chunk = TraceChunk {
                spans,
                ..Default::default()
            };
            assert_eq!(git_commit_sha(&chunk), expected, "{name}");
        }
    }

    #[tokio::test]
    async fn test_git_commit_sha_payloads_follow_setting() {
        for (enabled, expected) in [(true, vec!["", "sha-a", "sha-b"]), (false, vec![""])] {
            assert_eq!(flush_shas(enabled).await, expected, "enabled={enabled}");
        }
    }

    /// Adds chunks with SHAs `sha-a`, `sha-b` and none, then returns the sorted SHAs of the
    /// flushed payloads.
    async fn flush_shas(git_commit_sha_enabled: bool) -> Vec<String> {
        let mut config = create_tcp_test_config(0);
        config.agent_stats_git_commit_sha_enabled = git_commit_sha_enabled;
        let (service, handle) = StatsConcentratorService::new(Arc::new(config));
        tokio::spawn(service.run());

        let start = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        let server_chunk = |sha: Option<&str>| {
            let mut meta = HashMap::from([("span.kind".to_string(), "server".to_string())]);
            if let Some(sha) = sha {
                meta.insert(GIT_COMMIT_SHA_KEY.to_string(), sha.to_string());
            }
            TraceChunk {
                spans: vec![Span {
                    service: "my-service".to_string(),
                    name: "op".to_string(),
                    resource: "res".to_string(),
                    span_id: 1,
                    start,
                    duration: 1,
                    meta,
                    ..Default::default()
                }],
                ..Default::default()
            }
        };
        let metadata = make_metadata("dotnet", "my-service", "");
        for sha in [Some("sha-a"), Some("sha-b"), None] {
            handle
                .add_chunk(server_chunk(sha), Arc::clone(&metadata))
                .unwrap();
        }

        let mut shas: Vec<String> = handle
            .flush(true)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.git_commit_sha)
            .collect();
        shas.sort();
        shas
    }
}
