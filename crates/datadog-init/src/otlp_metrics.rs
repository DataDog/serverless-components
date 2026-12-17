// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTLP metrics to Datadog series and sketches, a port of the Go Agent's OTLP ingest
//! (opentelemetry-mapping-go `defaultTranslator` with the Agent's defaults: histograms as
//! distributions without count/sum metrics, summary quantiles as gauges, cumulative monotonic
//! sums as deltas with `initial_cumulative_monotonic_value: auto`, instrumentation scope tags).
//! Each point is its own series stamped with the point's time; nothing goes through the
//! aggregator. Metric names are kept (Go's metric remapping feature gate is off). Not ported:
//! host and cloud sources from resource attributes, the cache TTL.

use std::collections::{BTreeMap, HashMap};

use ddsketch::DDSketch;
use ddsketch::canonical::DDSketch as CanonicalDDSketch;
use ddsketch::canonical::Store as _;
use ddsketch::canonical::mapping::{IndexMapping, LogarithmicMapping};
use ddsketch::canonical::store::DenseStore;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::metrics::v1::{
    ExponentialHistogramDataPoint, HistogramDataPoint, NumberDataPoint, SummaryDataPoint,
    exponential_histogram_data_point::Buckets, metric::Data, number_data_point,
};

const DELTA: i32 = 1;
const CUMULATIVE: i32 = 2;
const NO_RECORDED_VALUE: u32 = 1;

/// Series type, as the Go translator's `DataType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Count,
    Rate,
    Gauge,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Serie {
    pub name: String,
    pub kind: Kind,
    /// Seconds (the point's time, rounded down).
    pub ts: u64,
    pub value: f64,
    pub tags: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Sketch {
    pub name: String,
    pub tags: Vec<String>,
    pub ts: i64,
    pub sketch: DDSketch,
}

#[derive(Debug, Default)]
pub(crate) struct Output {
    pub series: Vec<Serie>,
    pub sketches: Vec<Sketch>,
}

/// What the Go translator keeps per context: the last number (`numberCounter`) or extremum.
#[derive(Clone, Copy)]
enum Prev {
    Number { start: u64, ts: u64, value: f64 },
    Extremum { start: u64, ts: u64, value: f64 },
}

/// Name and tags of a series, and what else goes in Go's cache key.
#[derive(Clone)]
struct Dims {
    name: String,
    tags: Vec<String>,
    origin_id: String,
}

impl Dims {
    /// `tags` go before the current ones, as Go's `AddTags`.
    fn add_tags(&self, tags: Vec<String>) -> Dims {
        let mut all = tags;
        all.extend(self.tags.iter().cloned());
        Dims {
            tags: all,
            ..self.clone()
        }
    }

    fn with_attributes(&self, attributes: &[KeyValue]) -> Dims {
        self.add_tags(
            attributes
                .iter()
                .map(|kv| key_value_tag(&kv.key, &as_string(kv.value.as_ref())))
                .collect(),
        )
    }

    fn with_suffix(&self, suffix: &str) -> Dims {
        Dims {
            name: format!("{}.{suffix}", self.name),
            ..self.clone()
        }
    }

    /// Go's `Dimensions.String`: tags, name, host (always empty here) and origin ID, sorted.
    fn key(&self) -> String {
        let mut all = self.tags.clone();
        all.push(format!("name:{}", self.name));
        all.push("host:".to_string());
        all.push(format!("originID:{}", self.origin_id));
        all.sort();
        let mut key = String::new();
        for d in all {
            key.push_str(&d);
            key.push('\0');
        }
        key
    }
}

/// Metrics Go reports as a rate between points (`rateAsGaugeMetrics`).
const RATE_AS_GAUGE: [&str; 14] = [
    "kafka.net.bytes_out.rate",
    "kafka.net.bytes_in.rate",
    "kafka.replication.isr_shrinks.rate",
    "kafka.replication.isr_expands.rate",
    "kafka.replication.leader_elections.rate",
    "jvm.gc.minor_collection_count",
    "jvm.gc.major_collection_count",
    "jvm.gc.minor_collection_time",
    "jvm.gc.major_collection_time",
    "kafka.messages_in.rate",
    "kafka.request.produce.failed.rate",
    "kafka.request.fetch.failed.rate",
    "kafka.replication.unclean_leader_elections.rate",
    "kafka.log.flush_rate.rate",
];

pub(crate) struct Translator {
    prev: HashMap<String, Prev>,
    /// When the agent started, in Unix nanoseconds (Go's `startTime`).
    start: u64,
}

impl Translator {
    pub(crate) fn new(start: u64) -> Translator {
        Translator {
            prev: HashMap::new(),
            start,
        }
    }

    /// Go's `MapMetrics`. An error (a histogram with the wrong number of buckets) drops the whole
    /// request, as Go's exporter returns before sending.
    pub(crate) fn map(&mut self, request: &ExportMetricsServiceRequest) -> Result<Output, String> {
        let mut out = Output::default();
        for rm in &request.resource_metrics {
            let resource = rm
                .resource
                .as_ref()
                .map(|r| r.attributes.as_slice())
                .unwrap_or_default();
            let resource_tags = tags_from_attributes(resource);
            let origin_id = origin_id(resource);
            for sm in &rm.scope_metrics {
                let mut tags = resource_tags.clone();
                let scope = sm.scope.clone().unwrap_or_default();
                tags.push(key_value_tag("instrumentation_scope", &scope.name));
                tags.push(key_value_tag(
                    "instrumentation_scope_version",
                    &scope.version,
                ));
                for kv in &scope.attributes {
                    tags.push(key_value_tag(&kv.key, &as_string(kv.value.as_ref())));
                }
                for m in &sm.metrics {
                    let dims = Dims {
                        name: m.name.clone(),
                        tags: tags.clone(),
                        origin_id: origin_id.clone(),
                    };
                    self.map_metric(&dims, m.data.as_ref(), &mut out)?;
                }
            }
        }
        Ok(out)
    }

    fn map_metric(
        &mut self,
        dims: &Dims,
        data: Option<&Data>,
        out: &mut Output,
    ) -> Result<(), String> {
        match data {
            Some(Data::Gauge(g)) => numbers(dims, Kind::Gauge, &g.data_points, out),
            Some(Data::Sum(s)) => match s.aggregation_temporality {
                CUMULATIVE if s.is_monotonic => self.monotonic(dims, &s.data_points, out),
                CUMULATIVE => numbers(dims, Kind::Gauge, &s.data_points, out),
                DELTA => numbers(dims, Kind::Count, &s.data_points, out),
                _ => {}
            },
            Some(Data::Histogram(h)) => match h.aggregation_temporality {
                DELTA | CUMULATIVE => {
                    let delta = h.aggregation_temporality == DELTA;
                    for p in &h.data_points {
                        self.histogram(dims, p, delta, out)?;
                    }
                }
                _ => {}
            },
            Some(Data::ExponentialHistogram(h)) if h.aggregation_temporality == DELTA => {
                for p in &h.data_points {
                    exponential_histogram(dims, p, out);
                }
            }
            Some(Data::Summary(s)) => self.summary(dims, &s.data_points, out),
            _ => {}
        }
        Ok(())
    }

    /// Go's `mapNumberMonotonicMetrics`: the change since the previous point; the first point
    /// only counts when it started after the agent did.
    fn monotonic(&mut self, dims: &Dims, points: &[NumberDataPoint], out: &mut Output) {
        for (i, p) in points.iter().enumerate() {
            if p.flags & NO_RECORDED_VALUE != 0 {
                continue;
            }
            let (start, ts) = (p.start_time_unix_nano, p.time_unix_nano);
            let pd = dims.with_attributes(&p.attributes);
            let value = number(p);
            if !value.is_finite() {
                continue;
            }
            if RATE_AS_GAUGE.contains(&pd.name.as_str()) {
                let (dx, first, drop) = self.monotonic_diff(&pd, start, ts, value, true);
                if !drop && !first {
                    out.series.push(serie(&pd, Kind::Gauge, ts, dx));
                }
                continue;
            }
            let (dx, first, drop) = self.monotonic_diff(&pd, start, ts, value, false);
            if drop {
                continue;
            }
            if !first {
                out.series.push(serie(&pd, Kind::Count, ts, dx));
            } else if i == 0 && self.keep_initial(start, ts) {
                out.series.push(serie(&pd, Kind::Count, ts, value));
            }
        }
    }

    /// Go's `shouldConsumeInitialValue` in `auto` mode.
    fn keep_initial(&self, start: u64, ts: u64) -> bool {
        self.start < start && start != ts
    }

    /// Go's `putAndGetMonotonic`: (change, first point, drop).
    fn monotonic_diff(
        &mut self,
        dims: &Dims,
        start: u64,
        ts: u64,
        value: f64,
        rate: bool,
    ) -> (f64, bool, bool) {
        let key = dims.key();
        let mut dx = 0.0;
        let mut first = true;
        if let Some(Prev::Number {
            start: old_start,
            ts: old_ts,
            value: old,
        }) = self.prev.get(&key).copied()
        {
            if old_ts >= ts {
                return (0.0, false, true);
            }
            dx = value - old;
            if rate {
                dx /= (ts - old_ts) as f64 / 1e9;
            }
            first = !not_first(start, ts, old_start) || dx < 0.0;
        }
        self.prev.insert(key, Prev::Number { start, ts, value });
        (dx, first, false)
    }

    /// Go's `putAndGetDiff`: the change, if there is a previous point of the same run.
    fn diff(&mut self, dims: &Dims, start: u64, ts: u64, value: f64) -> Option<f64> {
        let key = dims.key();
        let mut result = None;
        if let Some(Prev::Number {
            start: old_start,
            ts: old_ts,
            value: old,
        }) = self.prev.get(&key).copied()
        {
            if old_ts > ts {
                return None;
            }
            result = not_first(start, ts, old_start).then_some(value - old);
        }
        self.prev.insert(key, Prev::Number { start, ts, value });
        result
    }

    /// Go's `putAndCheckExtrema`: whether the extremum may come from an earlier window.
    fn extremum(&mut self, dims: &Dims, start: u64, ts: u64, value: f64, min: bool) -> bool {
        let key = dims.key();
        let mut earlier = false;
        if let Some(Prev::Extremum {
            start: old_start,
            ts: old_ts,
            value: old,
        }) = self.prev.get(&key).copied()
        {
            if old_ts > ts {
                return false;
            }
            let not_first = not_first(start, ts, old_start);
            earlier = if min {
                (not_first && value < old) || value > old
            } else {
                (not_first && value > old) || value < old
            };
        }
        self.prev.insert(key, Prev::Extremum { start, ts, value });
        earlier
    }

    /// Go's `MapSummaryMetrics` with quantiles on.
    fn summary(&mut self, dims: &Dims, points: &[SummaryDataPoint], out: &mut Output) {
        for (i, p) in points.iter().enumerate() {
            if p.flags & NO_RECORDED_VALUE != 0 {
                continue;
            }
            let (start, ts) = (p.start_time_unix_nano, p.time_unix_nano);
            let pd = dims.with_attributes(&p.attributes);
            let count_dims = pd.with_suffix("count");
            let value = p.count as f64;
            let (dx, first, drop) = self.monotonic_diff(&count_dims, start, ts, value, false);
            if !drop && dx.is_finite() {
                if !first {
                    out.series.push(serie(&count_dims, Kind::Count, ts, dx));
                } else if i == 0 && self.keep_initial(start, ts) {
                    out.series.push(serie(&count_dims, Kind::Count, ts, value));
                }
            }
            let sum_dims = pd.with_suffix("sum");
            if p.sum.is_finite()
                && let Some(dx) = self.diff(&sum_dims, start, ts, p.sum)
            {
                out.series.push(serie(&sum_dims, Kind::Count, ts, dx));
            }
            let quantile_dims = pd.with_suffix("quantile");
            for q in &p.quantile_values {
                if !q.value.is_finite() {
                    continue;
                }
                let d = quantile_dims.add_tags(vec![format!("quantile:{}", GoFloat(q.quantile))]);
                out.series.push(serie(&d, Kind::Gauge, ts, q.value));
            }
        }
    }

    /// Go's `MapHistogramMetrics` in distributions mode, without count/sum metrics.
    fn histogram(
        &mut self,
        dims: &Dims,
        p: &HistogramDataPoint,
        delta: bool,
        out: &mut Output,
    ) -> Result<(), String> {
        if p.flags & NO_RECORDED_VALUE != 0 {
            return Ok(());
        }
        let (start, ts) = (p.start_time_unix_nano, p.time_unix_nano);
        let pd = dims.with_attributes(&p.attributes);
        let mut ok = true;
        let mut count = 0_u64;
        let mut sum = 0.0;
        if delta {
            count = p.count;
        } else {
            match self.diff(&pd.with_suffix("count"), start, ts, p.count as f64) {
                Some(dx) if dx >= 0.0 => count = dx as u64,
                _ => ok = false,
            }
        }
        let p_sum = p.sum.unwrap_or_default();
        if !p_sum.is_finite() {
            ok = false;
        } else if delta {
            sum = p_sum;
        } else if let Some(dx) = self.diff(&pd.with_suffix("sum"), start, ts, p_sum) {
            sum = dx;
        } else {
            ok = false;
        }
        let mut min_earlier = false;
        if let Some(min) = p.min {
            min_earlier = delta || self.extremum(&pd.with_suffix("min"), start, ts, min, true);
        }
        let mut max_earlier = false;
        if let Some(max) = p.max {
            max_earlier = delta || self.extremum(&pd.with_suffix("max"), start, ts, max, false);
        }

        // Go's getSketchBuckets.
        let (mut counts, mut bounds) = (p.bucket_counts.clone(), p.explicit_bounds.clone());
        if !counts.is_empty() && counts.len() != bounds.len() + 1 {
            return Err(format!(
                "histogram {:?} has {} bucket counts but {} explicit bounds (expected counts == bounds+1)",
                pd.name,
                counts.len(),
                bounds.len()
            ));
        }
        if counts.is_empty() && ok {
            if let (true, Some(min)) = (min_earlier, p.min) {
                counts.push(0);
                bounds.push(min);
            }
            counts.push(count);
            if let (true, Some(max)) = (max_earlier, p.max) {
                counts.push(0);
                bounds.push(max);
            }
        }
        let mut buckets = Vec::new();
        let (mut min_bound, mut max_bound) = (0.0, 0.0);
        let mut min_bound_set = false;
        let mut inserted = 0.0;
        for (j, &c) in counts.iter().enumerate() {
            let (lower, upper) = bounds_of(&bounds, j);
            let mut c = c as f64;
            if !delta {
                let bucket_dims = pd.add_tags(vec![
                    format!("lower_bound:{}", GoFloat(lower)),
                    format!("upper_bound:{}", GoFloat(upper)),
                ]);
                match self.diff(&bucket_dims, start, ts, c) {
                    Some(dx) if dx >= 0.0 => c = dx,
                    _ => c = 0.0,
                }
            }
            inserted += c;
            if inserted > DDSketch::max_observation_count() as f64 {
                // Go drops the sketch (and warns).
                return Ok(());
            }
            let (l, u) = interpolation_bounds(lower, upper);
            if l > u {
                return Err(format!(
                    "histogram {:?} has non-monotonic boundaries",
                    pd.name
                ));
            }
            buckets.push(ddsketch::Bucket {
                upper_limit: upper,
                count: c as u64,
            });
            if c > 0.0 {
                if !min_bound_set {
                    min_bound = lower;
                    min_bound_set = true;
                }
                max_bound = upper;
            }
        }
        let mut sketch = DDSketch::default();
        sketch.insert_interpolate_buckets(buckets)?;
        if sketch.is_empty() {
            return Ok(());
        }
        if ok {
            sketch.set_count(count);
            sketch.set_sum(sum);
            sketch.set_avg(sum / count as f64);
        }
        let mut min = sketch.stored_min();
        let mut max = sketch.stored_max();
        if min_bound_set {
            if min_bound.is_finite() {
                min = min_bound;
            }
            if max_bound.is_finite() {
                max = max_bound;
            }
        }
        if let (true, Some(p_min)) = (min_earlier, p.min) {
            min = p_min;
        } else if let Some(p_min) = p.min {
            min = p_min.max(min);
        }
        if let (true, Some(p_max)) = (max_earlier, p.max) {
            max = p_max;
        } else if let Some(p_max) = p.max {
            max = p_max.min(max);
        }
        if min > max {
            if p.min == Some(min) {
                max = min;
            } else {
                min = max;
            }
        }
        sketch.set_min(min);
        sketch.set_max(max);
        out.sketches.push(Sketch {
            name: pd.name.clone(),
            tags: pd.tags.clone(),
            ts: (ts / 1_000_000_000) as i64,
            sketch,
        });
        Ok(())
    }
}

/// An OTLP/JSON export request. opentelemetry-proto reads 64-bit integers written as strings
/// everywhere except `asInt`, so those become numbers first, and it needs every field of an
/// exponential histogram point and its buckets, so missing ones get their default.
pub(crate) fn from_json(body: &[u8]) -> Result<ExportMetricsServiceRequest, String> {
    fn defaults(v: &mut serde_json::Value, fields: &[(&str, serde_json::Value)]) {
        if let serde_json::Value::Object(m) = v {
            for (k, d) in fields {
                m.entry(k.to_string()).or_insert_with(|| d.clone());
            }
        }
    }
    fn fix(v: &mut serde_json::Value) {
        use serde_json::json;
        match v {
            serde_json::Value::Object(m) => {
                if let Some(points) = m
                    .get_mut("exponentialHistogram")
                    .and_then(|h| h.get_mut("dataPoints"))
                    .and_then(|p| p.as_array_mut())
                {
                    for p in points {
                        defaults(
                            p,
                            &[
                                ("attributes", json!([])),
                                ("startTimeUnixNano", json!(0)),
                                ("timeUnixNano", json!(0)),
                                ("count", json!(0)),
                                ("scale", json!(0)),
                                ("zeroCount", json!(0)),
                                ("flags", json!(0)),
                                ("exemplars", json!([])),
                                ("zeroThreshold", json!(0.0)),
                            ],
                        );
                        for side in ["positive", "negative"] {
                            if let Some(b) = p.get_mut(side) {
                                defaults(b, &[("offset", json!(0)), ("bucketCounts", json!([]))]);
                            }
                        }
                    }
                }
                for (k, x) in m.iter_mut() {
                    if k == "asInt" {
                        if let Some(n) = x.as_str().and_then(|s| s.parse::<i64>().ok()) {
                            *x = n.into();
                        }
                    } else {
                        fix(x);
                    }
                }
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(fix),
            _ => {}
        }
    }
    let mut v: serde_json::Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    fix(&mut v);
    serde_json::from_value(v).map_err(|e| e.to_string())
}

/// Go's `isNotFirstPoint`.
fn not_first(start: u64, ts: u64, old_start: u64) -> bool {
    start == 0 || (start != ts && start == old_start)
}

/// Go's `mapNumberMetrics`: one series per point. `datadog.metric.as_type: rate` makes a delta
/// sum a rate (interval 0, so the value is unchanged).
fn numbers(dims: &Dims, kind: Kind, points: &[NumberDataPoint], out: &mut Output) {
    for p in points {
        if p.flags & NO_RECORDED_VALUE != 0 {
            continue;
        }
        let pd = dims.with_attributes(&p.attributes);
        let value = number(p);
        if !value.is_finite() {
            continue;
        }
        let as_rate = p.attributes.iter().any(|kv| {
            kv.key == "datadog.metric.as_type"
                && matches!(&kv.value, Some(AnyValue { value: Some(any_value::Value::StringValue(s)) }) if s.eq_ignore_ascii_case("rate"))
        });
        let kind = if as_rate && kind == Kind::Count {
            Kind::Rate
        } else {
            kind
        };
        out.series.push(serie(&pd, kind, p.time_unix_nano, value));
    }
}

/// A point's value; none is 0, as in Go.
fn number(p: &NumberDataPoint) -> f64 {
    match p.value {
        Some(number_data_point::Value::AsDouble(v)) => v,
        Some(number_data_point::Value::AsInt(v)) => v as f64,
        None => 0.0,
    }
}

fn serie(dims: &Dims, kind: Kind, ts_nanos: u64, value: f64) -> Serie {
    Serie {
        name: dims.name.clone(),
        kind,
        ts: ts_nanos / 1_000_000_000,
        value,
        tags: dims.tags.clone(),
    }
}

/// Go's `getBounds`: bucket `j` is `(bounds[j-1], bounds[j]]`, open-ended at both ends.
fn bounds_of(bounds: &[f64], j: usize) -> (f64, f64) {
    let lower = if j == 0 {
        f64::NEG_INFINITY
    } else {
        bounds[j - 1]
    };
    let upper = if j >= bounds.len() {
        f64::INFINITY
    } else {
        bounds[j]
    };
    (lower, upper)
}

/// The bounds Go interpolates a bucket between.
fn interpolation_bounds(lower: f64, upper: f64) -> (f64, f64) {
    if upper == f64::INFINITY {
        (lower, lower)
    } else if lower == f64::NEG_INFINITY || (lower == 0.0 && upper > 0.0) {
        (upper, upper)
    } else {
        (lower, upper)
    }
}

/// Go's `MapExponentialHistogramMetrics` for one delta point.
fn exponential_histogram(dims: &Dims, p: &ExponentialHistogramDataPoint, out: &mut Output) {
    if p.flags & NO_RECORDED_VALUE != 0 {
        return;
    }
    let total = p.zero_count as f64
        + [&p.positive, &p.negative]
            .iter()
            .filter_map(|b| b.as_ref())
            .flat_map(|b| b.bucket_counts.iter())
            .map(|c| *c as f64)
            .sum::<f64>();
    if total > DDSketch::max_observation_count() as f64 {
        return;
    }
    let pd = dims.with_attributes(&p.attributes);
    let p_sum = p.sum.unwrap_or_default();
    let ok = p_sum.is_finite();
    let Ok(mut sketch) = exponential_to_sketch(p) else {
        return;
    };
    let (mut min, mut max) = (sketch.stored_min(), sketch.stored_max());
    if ok {
        sketch.set_count(p.count);
        sketch.set_sum(p_sum);
        sketch.set_avg(p_sum / p.count as f64);
        if p.count == 1 {
            min = p_sum;
            max = p_sum;
        }
    }
    if let Some(p_min) = p.min {
        min = p_min;
        max = max.max(p_min);
    }
    if let Some(p_max) = p.max {
        max = p_max;
        min = min.min(p_max);
    }
    sketch.set_min(min);
    sketch.set_max(max);
    out.sketches.push(Sketch {
        name: pd.name.clone(),
        tags: pd.tags.clone(),
        ts: (p.time_unix_nano / 1_000_000_000) as i64,
        sketch,
    });
}

/// Go's `exponentialHistogramToDDSketch` then `quantile.ConvertDDSketchIntoSketch`: the
/// buckets in a DDSketch of base 2^(2^-scale), remapped onto the agent sketch's bins with
/// counts split in proportion to the overlap, then rounded. Adapted from Saluki's port.
fn exponential_to_sketch(p: &ExponentialHistogramDataPoint) -> Result<DDSketch, String> {
    let to_store = |b: &Option<Buckets>| -> Result<DenseStore, String> {
        let mut store = DenseStore::new();
        if let Some(b) = b {
            for (j, &c) in b.bucket_counts.iter().enumerate() {
                if c == 0 {
                    continue;
                }
                let index =
                    i32::try_from(i64::from(b.offset) + j as i64).map_err(|e| e.to_string())?;
                store.add(index, c);
            }
        }
        Ok(store)
    };
    let neg_scale = p.scale.checked_neg().ok_or("scale cannot be negated")?;
    let gamma = 2_f64.powf(2_f64.powi(neg_scale));
    let mapping = LogarithmicMapping::new_with_gamma(gamma).map_err(str::to_string)?;
    let mut canonical =
        CanonicalDDSketch::new(mapping, to_store(&p.positive)?, to_store(&p.negative)?);
    canonical.add_n(0.0, p.zero_count);

    let target = DDSketch::remap_mapping();
    let source = canonical.mapping();
    let mut counts: BTreeMap<i32, f64> = BTreeMap::new();
    let mut zeroes = canonical.zero_count() as f64;
    let total: u64 = canonical.count();
    if total == 1 {
        // Go re-adds a single observation at the sketch's estimated sum.
        let sum: f64 = [
            (canonical.positive_store(), 1.0),
            (canonical.negative_store(), -1.0),
        ]
        .iter()
        .flat_map(|(s, sign)| {
            s.iter_non_zero_bins()
                .map(move |(i, c)| sign * source.value(i) * c as f64)
        })
        .sum();
        if sum == 0.0 {
            zeroes = 1.0;
        } else {
            let index = target.index(sum.abs());
            if index <= 0 {
                zeroes = 1.0;
            } else {
                zeroes = 0.0;
                counts.insert(if sum < 0.0 { -index } else { index }, 1.0);
            }
        }
    } else {
        for (store, sign) in [
            (canonical.positive_store(), 1),
            (canonical.negative_store(), -1),
        ] {
            if let (Some(lowest), Some(highest)) = (store.min_index(), store.max_index()) {
                for index in [lowest, highest.checked_add(1).ok_or("no upper bound")?] {
                    if !source.lower_bound(index).is_finite() {
                        return Err(format!("bucket index {index} cannot be remapped"));
                    }
                }
            }
            for (index, count) in store.iter_non_zero_bins() {
                let count = count as f64;
                let in_lower = source.lower_bound(index);
                if in_lower == 0.0 {
                    continue;
                }
                let in_upper = source.lower_bound(index.checked_add(1).ok_or("no upper bound")?);
                let in_size = in_upper - in_lower;
                let mut out_index = target.index(in_lower);
                while target.lower_bound(out_index) < in_upper {
                    if out_index >= i32::from(i16::MAX) {
                        return Err(format!("index value {out_index} exceeds the maximum"));
                    }
                    let lo = target.lower_bound(out_index).max(in_lower);
                    let hi = target.lower_bound(out_index + 1).min(in_upper);
                    let size = hi - lo;
                    if size > 0.0 {
                        let c = count * (size / in_size);
                        if out_index <= 0 {
                            zeroes += c;
                        } else {
                            *counts.entry(sign * out_index).or_default() += c;
                        }
                    }
                    out_index += 1;
                }
            }
        }
    }
    if zeroes != 0.0 {
        *counts.entry(0).or_default() += zeroes;
    }
    // Go's summary of the remapped sketch: bin values, lowest and highest.
    let value_of = |k: i32| match k {
        0 => 0.0,
        k if k < 0 => -target.value(-k),
        k => target.value(k),
    };
    let mut min = 0.0;
    let mut max = 0.0;
    let mut sum = 0.0;
    let mut first = true;
    for (&k, &c) in &counts {
        if c <= 0.0 {
            continue;
        }
        let v = value_of(k);
        if first {
            min = v;
            first = false;
        }
        max = v;
        sum += v * c;
    }
    // Go's convertFloatCountsToIntCounts.
    let mut bins = Vec::new();
    let (mut float_total, mut int_total) = (0.0_f64, 0_u64);
    for (k, c) in counts {
        let key = i16::try_from(k).map_err(|e| e.to_string())?;
        float_total += c;
        let rounded = (float_total.round() as u64).saturating_sub(int_total);
        int_total += rounded;
        let mut left = rounded;
        while left > 0 {
            let n = left.min(u64::from(u16::MAX));
            bins.push((key, n as u32));
            left -= n;
        }
    }
    let avg = if int_total == 0 {
        0.0
    } else {
        sum / int_total as f64
    };
    Ok(DDSketch::from_raw_parts(
        bins, int_total, min, max, sum, avg,
    ))
}

/// Go's `utils.FormatKeyValueTag`.
fn key_value_tag(key: &str, value: &str) -> String {
    if value.is_empty() {
        format!("{key}:n/a")
    } else {
        format!("{key}:{value}")
    }
}

/// pcommon `Value.AsString`.
fn as_string(v: Option<&AnyValue>) -> String {
    match v.and_then(|v| v.value.as_ref()) {
        Some(any_value::Value::StringValue(s)) => s.clone(),
        Some(any_value::Value::BoolValue(b)) => b.to_string(),
        Some(any_value::Value::IntValue(i)) => i.to_string(),
        Some(any_value::Value::DoubleValue(d)) => d.to_string(),
        Some(any_value::Value::BytesValue(b)) => base64_std(b),
        Some(v @ (any_value::Value::ArrayValue(_) | any_value::Value::KvlistValue(_))) => {
            to_json(v).to_string()
        }
        Some(any_value::Value::StringValueStrindex(_)) | None => String::new(),
    }
}

fn to_json(v: &any_value::Value) -> serde_json::Value {
    use serde_json::Value as J;
    match v {
        any_value::Value::StringValue(s) => J::String(s.clone()),
        any_value::Value::BoolValue(b) => J::Bool(*b),
        any_value::Value::IntValue(i) => J::from(*i),
        any_value::Value::DoubleValue(d) => J::from(*d),
        any_value::Value::BytesValue(b) => J::String(base64_std(b)),
        any_value::Value::ArrayValue(a) => J::Array(
            a.values
                .iter()
                .map(|x| x.value.as_ref().map_or(J::Null, to_json))
                .collect(),
        ),
        any_value::Value::KvlistValue(l) => J::Object(
            l.values
                .iter()
                .map(|kv| {
                    let v = kv
                        .value
                        .as_ref()
                        .and_then(|x| x.value.as_ref())
                        .map_or(J::Null, to_json);
                    (kv.key.clone(), v)
                })
                .collect(),
        ),
        any_value::Value::StringValueStrindex(_) => J::Null,
    }
}

fn base64_std(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A string attribute's value, or "" (pcommon `Value.Str`).
fn str_value(kv: &KeyValue) -> &str {
    match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
        Some(any_value::Value::StringValue(s)) => s,
        _ => "",
    }
}

const CORE_MAPPING: [(&str, &str); 6] = [
    ("deployment.environment", "env"),
    ("service.name", "service"),
    ("service.version", "version"),
    ("deployment.environment.name", "env"),
    ("service.namespace", "service.namespace"),
    ("service.instance.id", "service.instance.id"),
];

const KUBERNETES_MAPPING: [(&str, &str); 9] = [
    ("tags.datadoghq.com/env", "env"),
    ("tags.datadoghq.com/service", "service"),
    ("tags.datadoghq.com/version", "version"),
    ("app.kubernetes.io/name", "kube_app_name"),
    ("app.kubernetes.io/instance", "kube_app_instance"),
    ("app.kubernetes.io/version", "kube_app_version"),
    ("app.kubernetes.io/component", "kube_app_component"),
    ("app.kubernetes.io/part-of", "kube_app_part_of"),
    ("app.kubernetes.io/managed-by", "kube_app_managed_by"),
];

const KUBERNETES_DD_TAGS: &[&str] = &[
    "architecture",
    "availability-zone",
    "chronos_job",
    "chronos_job_owner",
    "cluster_name",
    "container_id",
    "container_name",
    "dd_remote_config_id",
    "dd_remote_config_rev",
    "display_container_name",
    "docker_image",
    "ecs_cluster_name",
    "ecs_container_name",
    "eks_fargate_node",
    "env",
    "git.commit.sha",
    "git.repository_url",
    "image_id",
    "image_name",
    "image_tag",
    "kube_app_component",
    "kube_app_instance",
    "kube_app_managed_by",
    "kube_app_name",
    "kube_app_part_of",
    "kube_app_version",
    "kube_container_name",
    "kube_cronjob",
    "kube_daemon_set",
    "kube_deployment",
    "kube_job",
    "kube_namespace",
    "kube_ownerref_kind",
    "kube_ownerref_name",
    "kube_priority_class",
    "kube_qos",
    "kube_replica_set",
    "kube_replication_controller",
    "kube_service",
    "kube_stateful_set",
    "language",
    "marathon_app",
    "mesos_task",
    "nomad_dc",
    "nomad_group",
    "nomad_job",
    "nomad_namespace",
    "nomad_task",
    "oshift_deployment",
    "oshift_deployment_config",
    "os_name",
    "os_version",
    "persistentvolumeclaim",
    "pod_name",
    "pod_phase",
    "rancher_container",
    "rancher_service",
    "rancher_stack",
    "region",
    "service",
    "short_image",
    "swarm_namespace",
    "swarm_service",
    "task_name",
    "task_family",
    "task_version",
    "task_arn",
    "version",
];

const CONTAINER_MAPPINGS: &[(&str, &str)] = &[
    ("container.id", "container_id"),
    ("container.name", "container_name"),
    ("container.image.name", "image_name"),
    ("container.image.tag", "image_tag"),
    ("container.image.tags", "image_tag"),
    ("container.runtime", "runtime"),
    ("cloud.provider", "cloud_provider"),
    ("cloud.region", "region"),
    ("cloud.availability_zone", "zone"),
    ("aws.ecs.task.family", "task_family"),
    ("aws.ecs.task.arn", "task_arn"),
    ("aws.ecs.cluster.arn", "ecs_cluster_name"),
    ("aws.ecs.task.revision", "task_version"),
    ("aws.ecs.container.arn", "ecs_container_name"),
    ("aws.eks.cluster.arn", "eks_cluster_arn"),
    ("k8s.container.name", "kube_container_name"),
    ("k8s.cluster.name", "kube_cluster_name"),
    ("k8s.deployment.name", "kube_deployment"),
    ("k8s.replicaset.name", "kube_replica_set"),
    ("k8s.statefulset.name", "kube_stateful_set"),
    ("k8s.daemonset.name", "kube_daemon_set"),
    ("k8s.job.name", "kube_job"),
    ("k8s.cronjob.name", "kube_cronjob"),
    ("k8s.namespace.name", "kube_namespace"),
    ("k8s.pod.name", "pod_name"),
    ("k8s.node.name", "kube_node"),
];

/// Go's `attributes.TagsFromAttributes` for resource attributes: the semantic-convention
/// mappings, Kubernetes labels and Datadog tags, container tags (`datadog.container.tag.*`
/// included), and the process and OS tags. Not ported: ECS cluster ARN splitting, and the App
/// Service, Lambda and GCP source dimensions.
fn tags_from_attributes(attrs: &[KeyValue]) -> Vec<String> {
    let mut tags = Vec::new();
    let mut process: [Option<String>; 4] = Default::default();
    let mut os_type = String::new();
    let process_keys = [
        "process.executable.name",
        "process.executable.path",
        "process.command",
        "process.command_line",
    ];
    for kv in attrs {
        let key = kv.key.as_str();
        let value = str_value(kv);
        if let Some(i) = process_keys.iter().position(|k| *k == key) {
            process[i] = Some(value.to_string());
        }
        if key == "os.type" {
            os_type = value.to_string();
        }
        for (otel, dd) in CORE_MAPPING.iter().chain(KUBERNETES_MAPPING.iter()) {
            if *otel == key && !value.is_empty() {
                tags.push(format!("{dd}:{value}"));
            }
        }
        if KUBERNETES_DD_TAGS.contains(&key) {
            tags.push(format!("{key}:{value}"));
        }
    }
    // Container tags: one per Datadog key (Go keeps them in a map).
    let mut container: Vec<(String, String)> = Vec::new();
    let set = |container: &mut Vec<(String, String)>, k: &str, v: String, overwrite: bool| {
        match container.iter_mut().find(|(ck, _)| ck == k) {
            Some(e) if overwrite => e.1 = v,
            Some(_) => {}
            None => container.push((k.to_string(), v)),
        }
    };
    for kv in attrs {
        let key = kv.key.as_str();
        if let Some((_, dd)) = CONTAINER_MAPPINGS.iter().find(|(o, _)| *o == key) {
            let value = match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(any_value::Value::ArrayValue(a)) if key == "container.image.tags" => a
                    .values
                    .first()
                    .and_then(|v| match &v.value {
                        Some(any_value::Value::StringValue(s)) => Some(s.clone()),
                        _ => None,
                    })
                    .unwrap_or_default(),
                _ => str_value(kv).to_string(),
            };
            if !value.is_empty() {
                set(&mut container, dd, value, true);
            }
        }
        if let Some(custom) = key.strip_prefix("datadog.container.tag.") {
            let value = str_value(kv);
            if !custom.is_empty() && !value.is_empty() {
                set(&mut container, custom, value.to_string(), false);
            }
        }
    }
    tags.extend(container.into_iter().map(|(k, v)| format!("{k}:{v}")));
    if let Some((i, v)) = process
        .iter()
        .enumerate()
        .find_map(|(i, v)| v.as_ref().filter(|v| !v.is_empty()).map(|v| (i, v)))
    {
        tags.push(format!("{}:{v}", process_keys[i]));
    }
    if !os_type.is_empty() {
        tags.push(format!("os.type:{os_type}"));
    }
    tags
}

/// Go's `OriginIDFromAttributes` (only part of the cache key here).
fn origin_id(attrs: &[KeyValue]) -> String {
    if let Some(kv) = attrs.iter().find(|kv| kv.key == "container.id") {
        format!("container_id://{}", as_string(kv.value.as_ref()))
    } else if let Some(kv) = attrs.iter().find(|kv| kv.key == "k8s.pod.uid") {
        format!("kubernetes_pod_uid://{}", as_string(kv.value.as_ref()))
    } else {
        String::new()
    }
}

/// Go's `formatFloat` (`strconv.FormatFloat(f, 'g', -1, 64)`, plus `.0` on whole numbers).
/// From Saluki's port.
struct GoFloat(f64);

impl std::fmt::Display for GoFloat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let v = self.0;
        if v == f64::INFINITY {
            return f.write_str("inf");
        } else if v == f64::NEG_INFINITY {
            return f.write_str("-inf");
        } else if v.is_nan() {
            return f.write_str("nan");
        } else if v == 0.0 {
            return f.write_str("0");
        }
        if v.abs() < 1e-4 || v.abs() >= 1e21 || v.abs() >= 1e6 {
            let s = format!("{v:e}");
            let (mantissa, exp) = s.split_once('e').unwrap_or((&s, "0"));
            let (sign, digits) = match exp.strip_prefix('-') {
                Some(d) => ("-", d),
                None => ("+", exp),
            };
            if digits.len() < 2 {
                write!(f, "{mantissa}e{sign}0{digits}")?;
            } else {
                write!(f, "{mantissa}e{sign}{digits}")?;
            }
        } else {
            write!(f, "{v}")?;
        }
        if v == v.floor() {
            f.write_str(".0")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The harness's `metrics-otlp-shapes` payload, stamped at `NOW` ns.
    const NOW: u64 = 1_800_000_000_000_000_000;

    fn shapes() -> ExportMetricsServiceRequest {
        let body = include_str!("../testdata/otlp_shapes.json");
        let stamped = regex::Regex::new(r"\{now([+-]\d+)?\}")
            .unwrap()
            .replace_all(body, |c: &regex::Captures| {
                let ms: i64 = c.get(1).map_or(0, |m| m.as_str().parse().unwrap());
                (NOW as i64 + ms * 1_000_000).to_string()
            });
        from_json(stamped.as_bytes()).unwrap()
    }

    fn series(out: &Output) -> Vec<(String, Kind, f64, Vec<String>)> {
        out.series
            .iter()
            .map(|s| (s.name.clone(), s.kind, s.value, s.tags.clone()))
            .collect()
    }

    #[test]
    fn maps_the_shapes_payload_like_go() {
        // Go 1.13.0's output for the same payload (harness metrics-otlp-shapes).
        let common: Vec<String> = [
            "service:parity-svc",
            "env:parity-env",
            "version:1.2.3",
            "container_id:parity-cid",
            "instrumentation_scope:parity.scope",
            "instrumentation_scope_version:0.1",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let with = |extra: &[&str]| {
            let mut t: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
            t.extend(common.iter().cloned());
            t
        };
        let mut t = Translator::new(NOW - 10_000_000_000);
        let out = t.map(&shapes()).unwrap();
        let want = vec![
            ("system.parity".to_string(), Kind::Gauge, 1.0, with(&[])),
            (
                "parity.otlp.gauge".to_string(),
                Kind::Gauge,
                1.5,
                with(&["k:v", "n:3"]),
            ),
            (
                "parity.otlp.delta_nonmono".into(),
                Kind::Count,
                4.0,
                with(&[]),
            ),
            ("parity.otlp.delta_mono".into(), Kind::Count, 2.0, with(&[])),
            (
                "parity.otlp.cum_nonmono".into(),
                Kind::Gauge,
                7.0,
                with(&[]),
            ),
            ("parity.otlp.cum".into(), Kind::Count, 5.0, with(&[])),
            ("parity.otlp.cum".into(), Kind::Count, 3.0, with(&[])),
            ("parity.otlp.cum".into(), Kind::Count, 3.0, with(&[])),
            ("parity.otlp.cum".into(), Kind::Count, 6.0, with(&[])),
            ("parity.otlp.cum_old".into(), Kind::Count, 2.0, with(&[])),
            (
                "parity.otlp.summary.count".into(),
                Kind::Count,
                3.0,
                with(&[]),
            ),
            (
                "parity.otlp.summary.quantile".into(),
                Kind::Gauge,
                2.0,
                with(&["quantile:0.5"]),
            ),
            (
                "parity.otlp.summary.quantile".into(),
                Kind::Gauge,
                3.0,
                with(&["quantile:1.0"]),
            ),
        ];
        assert_eq!(series(&out), want);
        assert!(out.series.iter().all(|s| s.ts == NOW / 1_000_000_000));

        // (name, cnt, min, max, sum, bins)
        type Want<'a> = (&'a str, u64, f64, f64, f64, Vec<(i32, u32)>);
        let want: Vec<Want> = vec![
            (
                "parity.otlp.hist",
                4,
                0.5,
                7.0,
                10.0,
                vec![(1338, 2), (1409, 1), (1442, 1)],
            ),
            // Go: max 5.015009921317152 (the bin bound, computed with other float steps).
            (
                "parity.otlp.hist_cum",
                3,
                1.0,
                5.015009921317149,
                6.0,
                vec![(1338, 2), (1442, 1)],
            ),
            (
                "parity.otlp.exphist",
                3,
                0.0,
                3.0,
                6.0,
                vec![(0, 1), (1364, 1), (1409, 1)],
            ),
        ];
        let got: Vec<Want> = out
            .sketches
            .iter()
            .map(|s| {
                let bins = s
                    .sketch
                    .bins()
                    .iter()
                    .map(|b| (b.key(), b.count()))
                    .collect();
                (
                    s.name.as_str(),
                    s.sketch.count(),
                    s.sketch.stored_min(),
                    s.sketch.stored_max(),
                    s.sketch.stored_sum(),
                    bins,
                )
            })
            .collect();
        assert_eq!(got, want);
        assert_eq!(out.sketches[0].tags, with(&["k:h"]));
    }

    #[test]
    fn delta_and_cumulative_sums() {
        let point = |start, ts, v| NumberDataPoint {
            start_time_unix_nano: start,
            time_unix_nano: ts,
            value: Some(number_data_point::Value::AsDouble(v)),
            ..Default::default()
        };
        let dims = Dims {
            name: "m".into(),
            tags: vec![],
            origin_id: String::new(),
        };
        // (points, agent start) -> counts
        let cases: Vec<(Vec<NumberDataPoint>, u64, Vec<f64>)> = vec![
            // A first point that started before the agent only sets the baseline.
            (vec![point(5, 10, 3.0), point(5, 20, 4.0)], 100, vec![1.0]),
            // Started after the agent: the first value counts.
            (
                vec![point(150, 160, 3.0), point(150, 170, 4.0)],
                100,
                vec![3.0, 1.0],
            ),
            // No start time: every later point is a change, a decrease is a reset.
            (
                vec![point(0, 10, 3.0), point(0, 20, 1.0), point(0, 30, 2.0)],
                100,
                vec![1.0],
            ),
            // Same or older time: dropped.
            (
                vec![point(0, 10, 3.0), point(0, 10, 9.0), point(0, 20, 4.0)],
                100,
                vec![1.0],
            ),
            // A new start time is a new run.
            (
                vec![point(5, 10, 3.0), point(15, 20, 1.0), point(15, 30, 4.0)],
                100,
                vec![3.0],
            ),
        ];
        for (points, start, want) in cases {
            let mut t = Translator::new(start);
            let mut out = Output::default();
            t.monotonic(&dims, &points, &mut out);
            let got: Vec<f64> = out.series.iter().map(|s| s.value).collect();
            assert_eq!(got, want, "{points:?}");
        }
    }

    #[test]
    fn resource_attribute_tags() {
        let kv = |k: &str, v: &str| KeyValue {
            key: k.into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(v.into())),
            }),
            ..Default::default()
        };
        let int = |k: &str, v| KeyValue {
            key: k.into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::IntValue(v)),
            }),
            ..Default::default()
        };
        let cases: Vec<(Vec<KeyValue>, Vec<&str>)> = vec![
            (
                vec![
                    kv("service.name", "s"),
                    kv("custom", "x"),
                    int("service.version", 3),
                ],
                vec!["service:s"],
            ),
            (
                vec![kv("env", "e"), kv("deployment.environment.name", "p")],
                vec!["env:e", "env:p"],
            ),
            (
                vec![
                    kv("k8s.pod.name", "p"),
                    kv("datadog.container.tag.team", "t"),
                    kv("datadog.container.tag.pod_name", "x"),
                ],
                vec!["pod_name:p", "team:t"],
            ),
            (
                vec![
                    kv("process.command", "c"),
                    kv("process.executable.name", "e"),
                    kv("os.type", "linux"),
                ],
                vec!["process.executable.name:e", "os.type:linux"],
            ),
            (vec![kv("service.name", "")], vec![]),
        ];
        for (attrs, want) in cases {
            assert_eq!(tags_from_attributes(&attrs), want, "{attrs:?}");
        }
    }

    #[test]
    fn histogram_with_wrong_bucket_count_drops_the_request() {
        let body = r#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[
            {"name":"g","gauge":{"dataPoints":[{"asDouble":1}]}},
            {"name":"h","histogram":{"aggregationTemporality":1,"dataPoints":[{"count":"1","bucketCounts":["1"],"explicitBounds":[1]}]}}]}]}]}"#;
        let request: ExportMetricsServiceRequest = serde_json::from_str(body).unwrap();
        assert!(Translator::new(0).map(&request).is_err());
    }

    #[test]
    fn go_float() {
        let cases = [
            (0.0, "0"),
            (0.5, "0.5"),
            (1.0, "1.0"),
            (0.99, "0.99"),
            (1e-5, "1e-05"),
            (1e6, "1e+06.0"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
        ];
        for (v, want) in cases {
            assert_eq!(GoFloat(v).to_string(), want, "{v}");
        }
    }

    #[test]
    fn value_as_string() {
        let v = |x| Some(AnyValue { value: Some(x) });
        let cases = [
            (v(any_value::Value::IntValue(3)), "3"),
            (v(any_value::Value::DoubleValue(1.5)), "1.5"),
            (v(any_value::Value::BoolValue(true)), "true"),
            (
                v(any_value::Value::BytesValue(b"hi!?".to_vec())),
                "aGkhPw==",
            ),
            (None, ""),
        ];
        for (value, want) in cases {
            assert_eq!(as_string(value.as_ref()), want);
        }
    }
}
