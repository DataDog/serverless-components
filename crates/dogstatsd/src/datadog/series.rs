// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use serde::{Serialize, Serializer};

#[derive(Debug, Serialize, Clone, Copy)]
/// A single point in time
pub(crate) struct Point {
    /// The time at which the point exists
    pub(crate) timestamp: u64,
    /// The point's value
    pub(crate) value: f64,
}

#[derive(Debug, Serialize, Clone)]
/// A named resource
pub(crate) struct Resource {
    /// The name of this resource
    pub(crate) name: String,
    #[serde(rename = "type")]
    /// The kind of this resource
    pub(crate) kind: String,
}

#[derive(Debug, Clone, Copy)]
/// The kinds of metrics the Datadog API supports
pub(crate) enum DdMetricKind {
    /// An accumulating sum
    Count,
    /// An instantaneous value
    Gauge,
    /// A point sent as is, with no interval: the Go Agent's OTLP series (`Count`, `Rate` or
    /// `Gauge` there), which skip the aggregator.
    Raw(PointType),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// The intake type of a `DdMetricKind::Raw` point.
pub enum PointType {
    Count,
    Rate,
    Gauge,
}

impl Serialize for DdMetricKind {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match *self {
            DdMetricKind::Count | DdMetricKind::Raw(PointType::Count | PointType::Rate) => {
                serializer.serialize_u32(0)
            }
            DdMetricKind::Gauge | DdMetricKind::Raw(PointType::Gauge) => {
                serializer.serialize_u32(1)
            }
        }
    }
}

#[derive(Debug, Serialize, Clone)]
#[allow(clippy::struct_field_names)]
/// A named collection of `Point` instances.
pub(crate) struct Metric {
    /// The name of the point collection
    pub(crate) metric: &'static str,
    /// The collection of points
    pub(crate) points: [Point; 1],
    /// The resources associated with the points
    pub(crate) resources: Vec<Resource>,
    #[serde(rename = "type")]
    /// The kind of metric
    pub(crate) kind: DdMetricKind,
    pub(crate) tags: Vec<String>,
    /// The Go Agent's source type, e.g. `System` on its own heartbeat
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_type_name: Option<&'static str>,
    /// Optional metadata associated with the metric
    pub(crate) metadata: Option<Metadata>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Metadata {
    pub(crate) origin: Option<Origin>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Origin {
    pub(crate) origin_product: u32,
    pub(crate) origin_sub_product: u32,
    pub(crate) origin_product_detail: u32,
}

#[derive(Debug, Serialize, Clone, Default)]
/// A collection of metrics as defined by the Datadog Metrics API.
// NOTE we have a number of `Vec` instances in this implementation that could
// otherwise be arrays, given that we have constants. Serializing to JSON would
// require us to avoid serializing None or Uninit values, so there's some custom
// work that's needed. For protobuf this more or less goes away.
pub struct Series {
    /// The collection itself
    pub(crate) series: Vec<Metric>,
}

impl Series {
    /// Returns the number of individual metrics in this batch.
    pub fn len(&self) -> usize {
        self.series.len()
    }

    /// Returns true if this batch contains no metrics.
    pub fn is_empty(&self) -> bool {
        self.series.is_empty()
    }

    /// Moves `other`'s metrics into this batch.
    pub fn extend(&mut self, other: Series) {
        self.series.extend(other.series);
    }

    /// One gauge point as the Go Agent's aggregator adds its own `datadog.agent.running`:
    /// stamped `timestamp`, with a source type and an origin that has only a product.
    #[must_use]
    pub fn agent_gauge(
        metric: &'static str,
        value: f64,
        timestamp: u64,
        tags: Vec<String>,
        source_type_name: &'static str,
        origin_product: u32,
    ) -> Series {
        Series {
            series: vec![Metric {
                metric,
                points: [Point { timestamp, value }],
                resources: Vec::new(),
                kind: DdMetricKind::Gauge,
                tags,
                source_type_name: Some(source_type_name),
                metadata: Some(Metadata {
                    origin: Some(Origin {
                        origin_product,
                        origin_sub_product: 0,
                        origin_product_detail: 0,
                    }),
                }),
            }],
        }
    }
}

impl Series {
    /// One point as the Go Agent's OTLP pipeline sends it, straight to the serializer: its own
    /// type, no interval, the point's timestamp, the tags in order, and an origin with only a
    /// product.
    #[must_use]
    pub fn point(
        metric: &str,
        kind: PointType,
        value: f64,
        timestamp: u64,
        tags: Vec<String>,
        origin_product: u32,
    ) -> Series {
        Series {
            series: vec![Metric {
                metric: ustr::Ustr::from(metric).as_str(),
                points: [Point { timestamp, value }],
                resources: Vec::new(),
                kind: DdMetricKind::Raw(kind),
                tags,
                source_type_name: None,
                metadata: Some(Metadata {
                    origin: Some(Origin {
                        origin_product,
                        origin_sub_product: 0,
                        origin_product_detail: 0,
                    }),
                }),
            }],
        }
    }
}

/// Counts are sent as rates over a bucket.
use crate::constants::BUCKET_SECS;

impl Series {
    /// Encodes the series as the Go Agent does (see `SeriesFormat::Protobuf`).
    pub(crate) fn to_protobuf(&self) -> datadog_protos::metrics::MetricPayload {
        use datadog_protos::metrics::{
            MetricPayload, MetricPoint, MetricSeries, MetricType, Origin as ProtoOrigin,
            Resource as ProtoResource,
        };
        let mut payload = MetricPayload::new();
        for m in &self.series {
            let mut s = MetricSeries::new();
            s.metric = m.metric.to_string();
            s.tags = m.tags.clone();
            if let Some(source_type_name) = m.source_type_name {
                s.source_type_name = source_type_name.to_string();
            }
            let (kind, divisor, interval) = match m.kind {
                DdMetricKind::Count => (MetricType::RATE, BUCKET_SECS as f64, BUCKET_SECS),
                DdMetricKind::Gauge | DdMetricKind::Raw(PointType::Gauge) => {
                    (MetricType::GAUGE, 1.0, 0)
                }
                DdMetricKind::Raw(PointType::Count) => (MetricType::COUNT, 1.0, 0),
                DdMetricKind::Raw(PointType::Rate) => (MetricType::RATE, 1.0, 0),
            };
            s.type_ = kind.into();
            s.interval = interval;
            s.points = m
                .points
                .iter()
                .map(|p| {
                    let mut point = MetricPoint::new();
                    point.value = p.value / divisor;
                    point.timestamp = p.timestamp as i64;
                    point
                })
                .collect();
            s.resources = m
                .resources
                .iter()
                .map(|r| {
                    let mut res = ProtoResource::new();
                    res.type_ = r.kind.clone();
                    res.name = r.name.clone();
                    res
                })
                .collect();
            if let Some(o) = m.metadata.as_ref().and_then(|md| md.origin.as_ref()) {
                let mut origin = ProtoOrigin::new();
                origin.origin_product = o.origin_product;
                origin.origin_category = o.origin_sub_product;
                origin.origin_service = o.origin_product_detail;
                s.metadata.mut_or_insert_default().origin = protobuf::MessageField::some(origin);
            }
            payload.series.push(s);
        }
        payload
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_protobuf_sends_counts_as_rates() {
        // (kind, value) -> (type, value, interval)
        let cases = [
            (DdMetricKind::Count, 2.0, 2, 0.2, 10),
            (DdMetricKind::Gauge, 7.0, 3, 7.0, 0),
        ];
        for (kind, value, want_type, want_value, want_interval) in cases {
            let series = Series {
                series: vec![Metric {
                    metric: "m",
                    points: [Point {
                        timestamp: 1_700_000_000,
                        value,
                    }],
                    resources: vec![],
                    kind,
                    tags: vec!["a:b".to_string()],
                    source_type_name: None,
                    metadata: None,
                }],
            };
            let got = &series.to_protobuf().series[0];
            assert_eq!(got.type_.value(), want_type, "{kind:?}");
            assert_eq!(got.points[0].value, want_value, "{kind:?}");
            assert_eq!(got.points[0].timestamp, 1_700_000_000, "{kind:?}");
            assert_eq!(got.interval, want_interval, "{kind:?}");
            assert_eq!(got.tags, vec!["a:b".to_string()], "{kind:?}");
        }
    }

    #[test]
    fn point_is_sent_as_is() {
        // (type) -> (intake type, interval)
        let cases = [
            (PointType::Count, 1, 0),
            (PointType::Rate, 2, 0),
            (PointType::Gauge, 3, 0),
        ];
        for (kind, want_type, want_interval) in cases {
            let tags = vec!["z:1".to_string(), "a:2".to_string()];
            let series = Series::point("otlp.m", kind, 5.0, 1_700_000_000, tags.clone(), 19);
            let got = &series.to_protobuf().series[0];
            assert_eq!(got.metric, "otlp.m", "{kind:?}");
            assert_eq!(got.type_.value(), want_type, "{kind:?}");
            assert_eq!(got.interval, want_interval, "{kind:?}");
            assert_eq!(got.points[0].value, 5.0, "{kind:?}");
            assert_eq!(got.points[0].timestamp, 1_700_000_000, "{kind:?}");
            assert_eq!(got.tags, tags, "{kind:?}");
            assert_eq!(got.source_type_name, "", "{kind:?}");
            let origin = got.metadata.origin.as_ref().unwrap();
            assert_eq!(
                (
                    origin.origin_product,
                    origin.origin_category,
                    origin.origin_service
                ),
                (19, 0, 0),
                "{kind:?}"
            );
        }
    }
}
