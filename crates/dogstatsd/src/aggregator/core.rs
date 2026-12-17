// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The aggregation of metrics.

use crate::constants;
use crate::datadog::{
    self, Metadata as MetadataToShip, Metric as MetricToShip, Origin as OriginToShip, Series,
};
use crate::errors;
use crate::metric::{self, Metric, MetricValue, SortedTags};

use datadog_protos::metrics::{Dogsketch, Metadata, Sketch, SketchPayload};
use ddsketch::DDSketch;
use hashbrown::hash_table;
use protobuf::{Message, MessageField, SpecialFields};
use tracing::{error, warn};
use ustr::Ustr;

impl MetricValue {
    fn aggregate(&mut self, metric: Metric) {
        // safe because we know there's at least one value when we parse
        // TODO aggregating different types should return error
        match self {
            MetricValue::Count(count) => *count += metric.value.get_value().unwrap_or_default(),
            MetricValue::Gauge(gauge) => *gauge = metric.value.get_value().unwrap_or_default(),
            MetricValue::Distribution(distribution) => {
                if let Some(value) = metric.value.get_sketch() {
                    distribution.merge(value);
                }
            }
            MetricValue::Histogram(samples) => {
                if let MetricValue::Histogram(more) = metric.value {
                    samples.extend(more);
                }
            }
            MetricValue::Set(values) => {
                if let MetricValue::Set(more) = metric.value {
                    values.extend(more);
                }
            }
        }
    }

    pub fn get_value(&self) -> Option<f64> {
        match self {
            MetricValue::Count(count) => Some(*count),
            MetricValue::Gauge(gauge) => Some(*gauge),
            MetricValue::Distribution(_) | MetricValue::Histogram(_) | MetricValue::Set(_) => None,
        }
    }

    pub fn get_sketch(&self) -> Option<&DDSketch> {
        match self {
            MetricValue::Distribution(distribution) => Some(distribution),
            _ => None,
        }
    }
}

#[derive(Clone)]
// NOTE by construction we know that intervals and contexts do not explore the
// full space of usize but the type system limits how we can express this today.
pub struct Aggregator {
    tags: SortedTags,
    map: hash_table::HashTable<Metric>,
    max_batch_entries_single_metric: usize,
    max_batch_bytes_single_metric: u64,
    max_batch_entries_sketch_metric: usize,
    max_batch_bytes_sketch_metric: u64,
    max_context: usize,
}

impl Aggregator {
    /// Create a new instance of `Aggregator`
    ///
    /// # Errors
    ///
    /// Will fail at runtime if the type `INTERVALS` and `CONTEXTS` exceed their
    /// counterparts in `constants`. This would be better as a compile-time
    /// issue, although leaving this open allows for runtime configuration.
    #[allow(clippy::cast_precision_loss)]
    pub fn new(tags: SortedTags, max_context: usize) -> Result<Self, errors::Creation> {
        if max_context > constants::MAX_CONTEXTS {
            return Err(errors::Creation::Contexts);
        }
        Ok(Self {
            tags,
            map: hash_table::HashTable::new(),
            max_batch_entries_single_metric: constants::MAX_ENTRIES_SINGLE_METRIC,
            max_batch_bytes_single_metric: constants::MAX_SIZE_BYTES_SINGLE_METRIC,
            max_batch_entries_sketch_metric: constants::MAX_ENTRIES_SKETCH_METRIC,
            max_batch_bytes_sketch_metric: constants::MAX_SIZE_SKETCH_METRIC,
            max_context,
        })
    }

    /// Insert a `Metric` into the `Aggregator` at the current interval
    ///
    /// # Errors
    ///
    /// Function will return overflow error if more than
    /// `min(constants::MAX_CONTEXTS, CONTEXTS)` is exceeded.
    pub fn insert(&mut self, metric: Metric) -> Result<(), errors::Insert> {
        let id = metric::id(metric.name, &metric.tags, metric.timestamp);
        let len = self.map.len();

        match self.map.entry(
            id,
            |m| m.id == id,
            |m| metric::id(m.name, &m.tags, m.timestamp),
        ) {
            hash_table::Entry::Vacant(entry) => {
                if len >= self.max_context {
                    return Err(errors::Insert::Overflow);
                }
                entry.insert(metric);
            }
            hash_table::Entry::Occupied(mut entry) => {
                entry.get_mut().value.aggregate(metric);
            }
        }
        Ok(())
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }

    #[must_use]
    pub fn distributions_to_protobuf(&self) -> SketchPayload {
        let mut sketch_payload = SketchPayload::new();

        sketch_payload.sketches = self
            .map
            .iter()
            .filter_map(|entry| match entry.value {
                MetricValue::Distribution(_) => build_sketch(entry, self.tags.clone()),
                _ => None,
            })
            .collect();
        sketch_payload
    }

    #[must_use]
    pub fn consume_distributions(&mut self) -> Vec<SketchPayload> {
        self.consume_distributions_where(|_| true)
    }

    /// Consumes the distributions of buckets that start before `bucket`.
    #[must_use]
    pub fn consume_distributions_before(&mut self, bucket: i64) -> Vec<SketchPayload> {
        self.consume_distributions_where(|m| m.timestamp < bucket)
    }

    fn consume_distributions_where(
        &mut self,
        take: impl Fn(&Metric) -> bool,
    ) -> Vec<SketchPayload> {
        let mut batched_payloads = Vec::new();
        let mut sketch_payload = SketchPayload::new();
        let mut this_batch_size = 0u64;
        for sketch in self
            .map
            .extract_if(|entry| matches!(entry.value, MetricValue::Distribution(_)) && take(entry))
            .filter_map(|entry| build_sketch(&entry, self.tags.clone()))
        {
            let next_chunk_size = sketch.compute_size();

            if (sketch_payload.sketches.len() >= self.max_batch_entries_sketch_metric)
                || (this_batch_size + next_chunk_size >= self.max_batch_bytes_sketch_metric)
            {
                if this_batch_size == 0 {
                    warn!(
                        "Only one distribution exceeds max batch size, adding it anyway: {:?} with {}",
                        sketch.metric, next_chunk_size
                    );
                } else {
                    batched_payloads.push(sketch_payload);
                    sketch_payload = SketchPayload::new();
                    this_batch_size = 0u64;
                }
            }
            this_batch_size += next_chunk_size;
            sketch_payload.sketches.push(sketch);
        }
        if !sketch_payload.sketches.is_empty() {
            batched_payloads.push(sketch_payload);
        }
        batched_payloads
    }

    #[must_use]
    pub fn to_series(&self) -> Series {
        let mut series_payload = Series {
            series: Vec::with_capacity(1_024),
        };

        self.map
            .iter()
            .flat_map(|entry| match entry.value {
                MetricValue::Distribution(_) => Vec::new(),
                _ => build_metrics(entry, self.tags.clone()),
            })
            .for_each(|metric| series_payload.series.push(metric));
        series_payload
    }

    #[must_use]
    pub fn consume_metrics(&mut self) -> Vec<Series> {
        self.consume_metrics_where(|_| true)
    }

    /// Consumes the series of buckets that start before `bucket`.
    #[must_use]
    pub fn consume_metrics_before(&mut self, bucket: i64) -> Vec<Series> {
        self.consume_metrics_where(|m| m.timestamp < bucket)
    }

    fn consume_metrics_where(&mut self, take: impl Fn(&Metric) -> bool) -> Vec<Series> {
        let mut batched_payloads = Vec::new();
        let mut series_payload = Series {
            series: Vec::with_capacity(1_024),
        };
        let mut this_batch_size = 0u64;
        for metric in self
            .map
            .extract_if(|entry| !matches!(entry.value, MetricValue::Distribution(_)) && take(entry))
            .flat_map(|entry| build_metrics(&entry, self.tags.clone()))
        {
            // TODO serialization is made twice for each point. If we return a Vec<u8> we can avoid
            // that
            let serialized_metric_size = match serde_json::to_vec(&metric) {
                Ok(serialized_metric) => serialized_metric.len() as u64,
                Err(e) => {
                    error!("failed to serialize metric: {:?}", e);
                    0u64
                }
            };

            if serialized_metric_size > 0 {
                if (series_payload.series.len() >= self.max_batch_entries_single_metric)
                    || (this_batch_size + serialized_metric_size
                        >= self.max_batch_bytes_single_metric)
                {
                    if this_batch_size == 0 {
                        warn!(
                            "Only one metric exceeds max batch size, adding it anyway: {:?} with {}",
                            metric.metric, serialized_metric_size
                        );
                    } else {
                        batched_payloads.push(series_payload);
                        series_payload = Series {
                            series: Vec::with_capacity(1_024),
                        };
                        this_batch_size = 0u64;
                    }
                }
                series_payload.series.push(metric);
                this_batch_size += serialized_metric_size;
            }
        }

        if !series_payload.series.is_empty() {
            batched_payloads.push(series_payload);
        }
        batched_payloads
    }

    pub fn get_entry_by_id(
        &self,
        name: Ustr,
        tags: &Option<SortedTags>,
        timestamp: i64,
    ) -> Option<&Metric> {
        let id = metric::id(name, tags, timestamp);
        self.map.find(id, |m| m.id == id)
    }
}

fn build_sketch(entry: &Metric, mut base_tag_vec: SortedTags) -> Option<Sketch> {
    let sketch = entry.value.get_sketch()?;
    let mut dogsketch = Dogsketch::default();
    sketch.merge_to_dogsketch(&mut dogsketch);
    // TODO(Astuyve) allow users to specify timestamp
    dogsketch.set_ts(entry.timestamp);
    let mut sketch = Sketch::default();
    sketch.set_dogsketches(vec![dogsketch]);
    let name = entry.name.to_string();
    sketch.set_metric(name.clone());
    if let Some(tags) = entry.tags.clone() {
        base_tag_vec.extend(&tags);
    }
    sketch.set_tags(base_tag_vec.to_strings());

    if let Some(origin) = entry.find_origin(base_tag_vec) {
        sketch.set_metadata(Metadata {
            origin: MessageField::some(origin),
            special_fields: SpecialFields::default(),
        });
    }

    Some(sketch)
}

/// Builds the series of one aggregated entry: one for a count or gauge, one per aggregate for a
/// histogram.
fn build_metrics(entry: &Metric, mut base_tag_vec: SortedTags) -> Vec<MetricToShip> {
    let resources = entry
        .tags
        .as_ref()
        .map(SortedTags::to_resources)
        .unwrap_or_default();
    if let Some(tags) = entry.tags.clone() {
        base_tag_vec.extend(&tags);
    }
    let origin = entry.find_origin(base_tag_vec.clone());
    let tags = base_tag_vec.to_strings();

    let points = match &entry.value {
        MetricValue::Count(v) => vec![("", datadog::DdMetricKind::Count, *v)],
        MetricValue::Gauge(v) => vec![("", datadog::DdMetricKind::Gauge, *v)],
        #[allow(clippy::cast_precision_loss)]
        MetricValue::Set(values) => vec![("", datadog::DdMetricKind::Gauge, values.len() as f64)],
        MetricValue::Histogram(samples) => histogram_aggregates(samples),
        MetricValue::Distribution(_) => Vec::new(),
    };
    points
        .into_iter()
        .map(|(suffix, kind, value)| {
            let metric: &'static str = if suffix.is_empty() {
                entry.name.as_str()
            } else {
                Ustr::from(&format!("{}{suffix}", entry.name)).as_str()
            };
            MetricToShip {
                metric,
                resources: resources.clone(),
                kind,
                points: [datadog::Point {
                    value,
                    timestamp: entry.timestamp as u64,
                }],
                tags: tags.clone(),
                metadata: origin.as_ref().map(|o| MetadataToShip {
                    origin: Some(OriginToShip {
                        origin_product: o.origin_product,
                        origin_sub_product: o.origin_category,
                        origin_product_detail: o.origin_service,
                    }),
                }),
            }
        })
        .collect()
}

/// The Go Agent's default histogram aggregates (`max`, `median`, `avg`, `count`) and
/// percentile (`95percentile`), computed as its `Histogram.flush` does: weighted, over sorted
/// samples. `count` is the sum of the weights.
fn histogram_aggregates(samples: &[(f64, f64)]) -> Vec<(&'static str, datadog::DdMetricKind, f64)> {
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
    let Some(&(max, _)) = sorted.last() else {
        return Vec::new();
    };
    let count: f64 = sorted.iter().map(|(_, w)| w).sum();
    let sum: f64 = sorted.iter().map(|(v, w)| v * w).sum();
    // The first sample whose running weight passes `target`.
    let rank = |target: f64| {
        let mut weight = 0.0;
        sorted
            .iter()
            .find(|(_, w)| {
                weight += w;
                weight > target
            })
            .map_or(max, |(v, _)| *v)
    };
    use datadog::DdMetricKind::{Count, Gauge};
    vec![
        (".max", Gauge, max),
        (".median", Gauge, rank((count - 1.0) / 2.0)),
        (".avg", Gauge, sum / count),
        (".count", Count, count),
        (".95percentile", Gauge, rank((95.0 * count - 1.0) / 100.0)),
    ]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub mod tests {
    use crate::aggregator::Aggregator;
    use crate::metric;
    use crate::metric::{EMPTY_TAGS, SortedTags, parse};
    use datadog_protos::metrics::SketchPayload;
    use hashbrown::hash_table;
    use protobuf::Message;
    use std::sync::Mutex;

    const PRECISION: f64 = 0.000_000_01;

    const SINGLE_METRIC_SIZE: usize = 209; // taken from the test, size of a serialized metric with one tag and 1 digit counter value
    const SINGLE_DISTRIBUTION_SIZE: u64 = 140;
    const DEFAULT_TAGS: &str =
        "dd_extension_version:63-next,architecture:x86_64,_dd.compute_stats:1";

    pub fn assert_value(
        aggregator_mutex: &Mutex<Aggregator>,
        metric_id: &str,
        value: f64,
        tags: &str,
        timestamp: i64,
    ) {
        let aggregator = aggregator_mutex.lock().unwrap();
        if let Some(e) = aggregator.get_entry_by_id(
            metric_id.into(),
            &Some(SortedTags::parse(tags).unwrap()),
            timestamp,
        ) {
            let metric = e.value.get_value().unwrap();
            assert!((metric - value).abs() < PRECISION);
        } else {
            panic!("{}", format!("{metric_id} not found"));
        }
    }

    pub fn assert_sketch(
        aggregator_mutex: &Mutex<Aggregator>,
        metric_id: &str,
        value: f64,
        timestamp: i64,
    ) {
        let aggregator = aggregator_mutex.lock().unwrap();
        if let Some(e) = aggregator.get_entry_by_id(metric_id.into(), &None, timestamp) {
            let metric = e.value.get_sketch().unwrap();
            assert!((metric.max().unwrap() - value).abs() < PRECISION);
            assert!((metric.min().unwrap() - value).abs() < PRECISION);
            assert!((metric.sum().unwrap() - value).abs() < PRECISION);
            assert!((metric.avg().unwrap() - value).abs() < PRECISION);
        } else {
            panic!("{}", format!("{metric_id} not found"));
        }
    }

    #[test]
    fn consume_before_keeps_later_buckets() {
        // (packet, taken by consume_*_before(1_700_000_010))
        let cases = [
            ("c:1|c|T1700000005", true),
            ("c:1|c|T1700000015", false),
            ("d:1|d|T1700000009", true),
            ("d:1|d|T1700000010", false),
        ];
        for (packet, want) in cases {
            let mut aggregator = Aggregator::new(EMPTY_TAGS, 10).unwrap();
            aggregator.insert(parse(packet).unwrap()).unwrap();
            let series = aggregator.consume_metrics_before(1_700_000_010);
            let sketches = aggregator.consume_distributions_before(1_700_000_010);
            assert_eq!(!series.is_empty() || !sketches.is_empty(), want, "{packet}");
            let left =
                aggregator.consume_metrics().len() + aggregator.consume_distributions().len();
            assert_eq!(left, usize::from(!want), "{packet}");
        }
    }

    #[test]
    fn histogram_aggregates_match_go() {
        // samples -> (max, median, avg, count, 95percentile)
        type Case<'a> = (&'a [(f64, f64)], [f64; 5]);
        let cases: [Case; 4] = [
            (&[(5.0, 1.0)], [5.0, 5.0, 5.0, 1.0, 5.0]),
            (
                &[(3.0, 1.0), (1.0, 1.0), (4.0, 1.0), (2.0, 1.0)],
                [4.0, 2.0, 2.5, 4.0, 4.0],
            ),
            (&[(5.0, 2.0)], [5.0, 5.0, 5.0, 2.0, 5.0]),
            (&[(1.0, 1.0), (9.0, 3.0)], [9.0, 9.0, 7.0, 4.0, 9.0]),
        ];
        for (samples, want) in cases {
            let got: Vec<(&str, f64)> = super::histogram_aggregates(samples)
                .into_iter()
                .map(|(name, _, v)| (name, v))
                .collect();
            let names = [".max", ".median", ".avg", ".count", ".95percentile"];
            let want: Vec<(&str, f64)> = names.into_iter().zip(want).collect();
            assert_eq!(got, want, "{samples:?}");
        }
    }

    #[test]
    fn histograms_and_sets_flush_as_go_series() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 10).unwrap();
        for packet in [
            "h:5|h|T1700000000",
            "s:a|s|T1700000000",
            "s:b|s|T1700000000",
            "s:a|s|T1700000000",
        ] {
            let metric = metric::parse_with_histograms_and_sets(packet).unwrap();
            aggregator.insert(metric).unwrap();
        }
        let mut got: Vec<(String, f64)> = aggregator.consume_metrics()[0]
            .series
            .iter()
            .map(|m| (m.metric.to_string(), m.points[0].value))
            .collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        let want = [
            ("h.95percentile", 5.0),
            ("h.avg", 5.0),
            ("h.count", 1.0),
            ("h.max", 5.0),
            ("h.median", 5.0),
            ("s", 2.0),
        ];
        let want: Vec<(String, f64)> = want.iter().map(|(n, v)| (n.to_string(), *v)).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn insertion() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 2).unwrap();

        let metric1 = parse("test:1|c|#k:v").expect("metric parse failed");
        let metric2 = parse("foo:1|c|#k:v").expect("metric parse failed");

        assert!(aggregator.insert(metric1).is_ok());
        assert!(aggregator.insert(metric2).is_ok());

        // Both unique contexts get one slot.
        assert_eq!(aggregator.map.len(), 2);
    }

    #[test]
    fn distribution_insertion() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 2).unwrap();

        let metric1 = parse("test:1|d|#k:v").expect("metric parse failed");
        let metric2 = parse("foo:1|d|#k:v").expect("metric parse failed");

        assert!(aggregator.insert(metric1).is_ok());
        assert!(aggregator.insert(metric2).is_ok());

        // Both unique contexts get one slot.
        assert_eq!(aggregator.map.len(), 2);
    }

    #[test]
    fn overflow() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 2).unwrap();
        let mut now = std::time::UNIX_EPOCH
            .elapsed()
            .expect("unable to poll clock, unrecoverable")
            .as_secs()
            .try_into()
            .unwrap_or_default();
        now = (now / 10) * 10;
        let metric1 = parse("test:1|c|#k:v").expect("metric parse failed");
        let metric2 = parse("foo:1|c|#k:v").expect("metric parse failed");
        let metric3 = parse("bar:1|c|#k:v").expect("metric parse failed");

        let id1 = metric::id(metric1.name, &metric1.tags, now);
        let id2 = metric::id(metric2.name, &metric2.tags, now);
        let id3 = metric::id(metric3.name, &metric3.tags, now);

        assert_ne!(id1, id2);
        assert_ne!(id1, id3);
        assert_ne!(id2, id3);

        assert!(aggregator.insert(metric1).is_ok());
        assert_eq!(aggregator.map.len(), 1);

        assert!(aggregator.insert(metric2.clone()).is_ok());
        assert!(aggregator.insert(metric2.clone()).is_ok());
        assert!(aggregator.insert(metric2).is_ok());
        assert_eq!(aggregator.map.len(), 2);

        assert!(aggregator.insert(metric3).is_err());
        assert_eq!(aggregator.map.len(), 2);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn clear() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 2).unwrap();
        let mut now = 1656581409;
        now = (now / 10) * 10;
        let metric1 = parse("test:3|c|#k1:v1|T1656581409").expect("metric parse failed");
        let metric2 = parse("foo:5|c|#k2:v2|T1656581409").expect("metric parse failed");

        assert!(aggregator.insert(metric1).is_ok());
        assert!(aggregator.insert(metric2).is_ok());

        assert_eq!(aggregator.map.len(), 2);
        if let Some(v) = aggregator.get_entry_by_id(
            "foo".into(),
            &Some(SortedTags::parse("k2:v2").unwrap()),
            now,
        ) {
            assert_eq!(v.value.get_value().unwrap(), 5f64);
        } else {
            panic!("failed to get value by id");
        }

        if let Some(v) = aggregator.get_entry_by_id(
            "test".into(),
            &Some(SortedTags::parse("k1:v1").unwrap()),
            now,
        ) {
            assert_eq!(v.value.get_value().unwrap(), 3f64);
        } else {
            panic!("failed to get value by id");
        }

        aggregator.clear();
        assert_eq!(aggregator.map.len(), 0);
    }

    #[test]
    fn to_series() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 2).unwrap();

        let metric1 = parse("test:1|c|#k1:v1,k2:v2").expect("metric parse failed");
        let metric2 = parse("foo:1|c|#k:v").expect("metric parse failed");
        let metric3 = parse("bar:1|c|#k:v").expect("metric parse failed");

        assert!(aggregator.insert(metric1).is_ok());
        assert!(aggregator.insert(metric2).is_ok());

        assert_eq!(aggregator.map.len(), 2);
        assert_eq!(aggregator.to_series().len(), 2);
        // to_series should not mutate the state
        assert_eq!(aggregator.map.len(), 2);
        assert_eq!(aggregator.to_series().len(), 2);
        assert_eq!(aggregator.map.len(), 2);

        assert!(aggregator.insert(metric3).is_err());
        assert_eq!(aggregator.to_series().len(), 2);
    }

    #[test]
    fn distributions_to_protobuf() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 2).unwrap();

        let metric1 = parse("test:1|d|#k:v").expect("metric parse failed");
        let metric2 = parse("foo:1|d|#k:v").expect("metric parse failed");

        assert!(aggregator.insert(metric1).is_ok());
        assert!(aggregator.insert(metric2).is_ok());

        assert_eq!(aggregator.map.len(), 2);
        assert_eq!(aggregator.distributions_to_protobuf().sketches().len(), 2);
        assert_eq!(aggregator.map.len(), 2);
        assert_eq!(aggregator.distributions_to_protobuf().sketches().len(), 2);
        assert_eq!(aggregator.map.len(), 2);
    }

    #[test]
    fn consume_distributions_ignore_single_metrics() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 1_000).unwrap();
        assert_eq!(aggregator.distributions_to_protobuf().sketches.len(), 0);

        assert!(
            aggregator
                .insert(parse("test1:1|d|#k:v".to_string().as_str()).expect("metric parse failed"))
                .is_ok()
        );
        assert_eq!(aggregator.distributions_to_protobuf().sketches.len(), 1);

        assert!(
            aggregator
                .insert(parse("foo:1|c|#k:v").expect("metric parse failed"))
                .is_ok()
        );
        assert_eq!(aggregator.distributions_to_protobuf().sketches.len(), 1);
    }

    #[test]
    fn consume_distributions_batch_entries() {
        let max_batch = 5;
        let tot = 12;
        let mut aggregator = Aggregator {
            tags: EMPTY_TAGS,
            map: hash_table::HashTable::new(),
            max_batch_entries_single_metric: 1_000,
            max_batch_bytes_single_metric: 1_000,
            max_batch_entries_sketch_metric: max_batch,
            max_batch_bytes_sketch_metric: 1_500,
            max_context: 1_000,
        };

        add_metrics(tot, &mut aggregator, "d".to_string());
        let batched = aggregator.consume_distributions();
        assert_eq!(aggregator.consume_distributions().len(), 0);

        assert_eq!(batched.len(), 3);
        assert_eq!(batched.first().unwrap().sketches.len(), max_batch);
        assert_eq!(batched.get(1).unwrap().sketches.len(), max_batch);
        assert_eq!(batched.get(2).unwrap().sketches.len(), tot - max_batch * 2);
    }

    #[test]
    fn consume_distributions_batch_bytes() {
        let expected_distribution_per_batch = 2;
        let total_number_of_distributions = 5;
        let max_bytes = SINGLE_DISTRIBUTION_SIZE * expected_distribution_per_batch as u64;
        let mut aggregator = Aggregator {
            tags: to_sorted_tags(),
            map: hash_table::HashTable::new(),
            max_batch_entries_single_metric: 1_000,
            max_batch_bytes_single_metric: 1_000,
            max_batch_entries_sketch_metric: 1_000,
            max_batch_bytes_sketch_metric: max_bytes,
            max_context: 1_000,
        };

        add_metrics(
            total_number_of_distributions,
            &mut aggregator,
            "d".to_string(),
        );
        let batched = aggregator.consume_distributions();

        assert_eq!(
            batched.len(),
            total_number_of_distributions / expected_distribution_per_batch + 1
        );
        assert_eq!(
            batched.first().unwrap().compute_size(),
            SINGLE_DISTRIBUTION_SIZE * expected_distribution_per_batch as u64
        );
        assert_eq!(
            batched.get(1).unwrap().compute_size(),
            SINGLE_DISTRIBUTION_SIZE * expected_distribution_per_batch as u64
        );
        assert_eq!(
            batched.get(2).unwrap().compute_size(),
            SINGLE_DISTRIBUTION_SIZE
        );
    }

    fn to_sorted_tags() -> SortedTags {
        SortedTags::parse(DEFAULT_TAGS).unwrap()
    }

    #[test]
    fn consume_distribution_one_element_bigger_than_max_size() {
        let max_bytes = 1;
        let tot = 5;
        let mut aggregator = Aggregator {
            tags: to_sorted_tags(),
            map: hash_table::HashTable::new(),
            max_batch_entries_single_metric: 1_000,
            max_batch_bytes_single_metric: 1_000,
            max_batch_entries_sketch_metric: 1_000,
            max_batch_bytes_sketch_metric: max_bytes,
            max_context: 1_000,
        };

        add_metrics(tot, &mut aggregator, "d".to_string());
        let batched = aggregator.consume_distributions();

        assert_eq!(batched.len(), tot);
        for a_batch in batched {
            assert_eq!(a_batch.compute_size(), SINGLE_DISTRIBUTION_SIZE);
        }
    }

    fn add_metrics(tot: usize, aggregator: &mut Aggregator, counter_or_distro: String) {
        for i in 1..=tot {
            assert!(
                aggregator
                    .insert(
                        parse(format!("test{i}:{i}|{counter_or_distro}|#k:v").as_str())
                            .expect("metric parse failed")
                    )
                    .is_ok()
            );
        }
    }

    #[test]
    fn consume_series_ignore_distribution() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 1_000).unwrap();

        assert_eq!(aggregator.consume_metrics().len(), 0);

        assert!(
            aggregator
                .insert(parse("test1:1|c|#k:v".to_string().as_str()).expect("metric parse failed"))
                .is_ok()
        );
        assert_eq!(aggregator.consume_distributions().len(), 0);
        assert_eq!(aggregator.consume_metrics().len(), 1);
        assert_eq!(aggregator.consume_metrics().len(), 0);

        assert!(
            aggregator
                .insert(parse("test1:1|c|#k:v".to_string().as_str()).expect("metric parse failed"))
                .is_ok()
        );
        assert!(
            aggregator
                .insert(parse("foo:1|d|#k:v").expect("metric parse failed"))
                .is_ok()
        );
        assert_eq!(aggregator.consume_metrics().len(), 1);
        assert_eq!(aggregator.consume_distributions().len(), 1);
        assert_eq!(aggregator.consume_distributions().len(), 0);
    }

    #[test]
    fn consume_series_batch_entries() {
        let max_batch = 5;
        let tot = 13;
        let mut aggregator = Aggregator {
            tags: EMPTY_TAGS,
            map: hash_table::HashTable::new(),
            max_batch_entries_single_metric: max_batch,
            max_batch_bytes_single_metric: 10_000,
            max_batch_entries_sketch_metric: 1_000,
            max_batch_bytes_sketch_metric: 1_500,
            max_context: 1_000,
        };

        add_metrics(tot, &mut aggregator, "c".to_string());

        let batched = aggregator.consume_metrics();
        assert_eq!(batched.len(), 3);
        assert_eq!(batched.first().unwrap().series.len(), max_batch);
        assert_eq!(batched.get(1).unwrap().series.len(), max_batch);
        assert_eq!(batched.get(2).unwrap().series.len(), tot - max_batch * 2);

        assert_eq!(aggregator.consume_metrics().len(), 0);
    }

    #[test]
    fn consume_metrics_batch_bytes() {
        let expected_metrics_per_batch = 2;
        let total_number_of_metrics = 5;
        let two_metrics_size = 406;
        let max_bytes = SINGLE_METRIC_SIZE * expected_metrics_per_batch + 13;
        let mut aggregator = Aggregator {
            tags: to_sorted_tags(),
            map: hash_table::HashTable::new(),
            max_batch_entries_single_metric: 1_000,
            max_batch_bytes_single_metric: max_bytes as u64,
            max_batch_entries_sketch_metric: 1_000,
            max_batch_bytes_sketch_metric: 1_000,
            max_context: 1_000,
        };

        add_metrics(total_number_of_metrics, &mut aggregator, "c".to_string());
        let batched = aggregator.consume_metrics();

        assert_eq!(
            batched.len(),
            total_number_of_metrics / expected_metrics_per_batch + 1
        );
        assert_eq!(
            serde_json::to_vec(batched.first().unwrap()).unwrap().len(),
            two_metrics_size
        );
        assert_eq!(
            serde_json::to_vec(batched.get(1).unwrap()).unwrap().len(),
            two_metrics_size
        );
        assert_eq!(
            serde_json::to_vec(batched.get(2).unwrap()).unwrap().len(),
            SINGLE_METRIC_SIZE
        );
    }

    #[test]
    fn consume_series_one_element_bigger_than_max_size() {
        let max_bytes = 1;
        let tot = 5;
        let mut aggregator = Aggregator {
            tags: to_sorted_tags(),
            map: hash_table::HashTable::new(),
            max_batch_entries_single_metric: 1_000,
            max_batch_bytes_single_metric: max_bytes,
            max_batch_entries_sketch_metric: 1_000,
            max_batch_bytes_sketch_metric: 1_000,
            max_context: 1_000,
        };

        add_metrics(tot, &mut aggregator, "c".to_string());
        let batched = aggregator.consume_metrics();

        assert_eq!(batched.len(), tot);
        for a_batch in batched {
            assert_eq!(
                serde_json::to_vec(&a_batch).unwrap().len(),
                SINGLE_METRIC_SIZE
            );
        }
    }

    #[test]
    fn distribution_serialized_deserialized() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 1_000).unwrap();

        add_metrics(10, &mut aggregator, "d".to_string());
        let distribution = aggregator.distributions_to_protobuf();
        assert_eq!(distribution.sketches().len(), 10);

        let serialized = distribution
            .write_to_bytes()
            .expect("Can't serialized proto");

        let deserialized =
            SketchPayload::parse_from_bytes(serialized.as_slice()).expect("failed to parse proto");

        assert_eq!(deserialized.sketches().len(), 10);
        assert_eq!(deserialized, distribution);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn count_aggregation_sums_values() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 10).unwrap();

        let m1 = parse("hits:3|c|#env:prod|T1656581409").expect("parse failed");
        let m2 = parse("hits:7|c|#env:prod|T1656581409").expect("parse failed");
        let m3 = parse("hits:5|c|#env:prod|T1656581409").expect("parse failed");

        aggregator.insert(m1).unwrap();
        aggregator.insert(m2).unwrap();
        aggregator.insert(m3).unwrap();

        // Same name + tags + timestamp bucket = one context, values summed
        assert_eq!(aggregator.map.len(), 1);

        let entry = aggregator
            .get_entry_by_id(
                "hits".into(),
                &Some(SortedTags::parse("env:prod").unwrap()),
                1656581400,
            )
            .unwrap();
        assert_eq!(entry.value.get_value().unwrap(), 15.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn gauge_aggregation_last_wins() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 10).unwrap();

        let m1 = parse("cpu:30.0|g|#host:a|T1656581409").expect("parse failed");
        let m2 = parse("cpu:55.0|g|#host:a|T1656581409").expect("parse failed");
        let m3 = parse("cpu:42.0|g|#host:a|T1656581409").expect("parse failed");

        aggregator.insert(m1).unwrap();
        aggregator.insert(m2).unwrap();
        aggregator.insert(m3).unwrap();

        // Same context, gauge = last value wins
        assert_eq!(aggregator.map.len(), 1);

        let entry = aggregator
            .get_entry_by_id(
                "cpu".into(),
                &Some(SortedTags::parse("host:a").unwrap()),
                1656581400,
            )
            .unwrap();
        assert_eq!(entry.value.get_value().unwrap(), 42.0);
    }

    #[test]
    fn distribution_aggregation_merges_sketches() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 10).unwrap();

        let m1 = parse("latency:10.0|d|#svc:web|T1656581409").expect("parse failed");
        let m2 = parse("latency:20.0|d|#svc:web|T1656581409").expect("parse failed");
        let m3 = parse("latency:30.0|d|#svc:web|T1656581409").expect("parse failed");

        aggregator.insert(m1).unwrap();
        aggregator.insert(m2).unwrap();
        aggregator.insert(m3).unwrap();

        // Same context, distributions merge into one sketch
        assert_eq!(aggregator.map.len(), 1);

        let entry = aggregator
            .get_entry_by_id(
                "latency".into(),
                &Some(SortedTags::parse("svc:web").unwrap()),
                1656581400,
            )
            .unwrap();
        let sketch = entry.value.get_sketch().unwrap();
        assert!((sketch.min().unwrap() - 10.0).abs() < PRECISION);
        assert!((sketch.max().unwrap() - 30.0).abs() < PRECISION);
        assert!((sketch.sum().unwrap() - 60.0).abs() < PRECISION);
        assert_eq!(sketch.count(), 3);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn mixed_metric_types_stay_separate() {
        let mut aggregator = Aggregator::new(EMPTY_TAGS, 10).unwrap();

        // Same name but different types and tags keep different contexts
        let count = parse("req:1|c|#route:a|T1656581409").expect("parse failed");
        let gauge = parse("req:5|g|#route:b|T1656581409").expect("parse failed");
        let dist = parse("req:100|d|#route:c|T1656581409").expect("parse failed");

        aggregator.insert(count).unwrap();
        aggregator.insert(gauge).unwrap();
        aggregator.insert(dist).unwrap();

        assert_eq!(aggregator.map.len(), 3);

        let series = aggregator.to_series();
        assert_eq!(series.len(), 2); // count + gauge

        let protos = aggregator.distributions_to_protobuf();
        assert_eq!(protos.sketches().len(), 1); // distribution
    }
}
