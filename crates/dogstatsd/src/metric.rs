// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use crate::errors::ParseError;
use crate::{constants, datadog};
use ddsketch::DDSketch;
use fnv::FnvHasher;
use protobuf::Chars;
use std::hash::{Hash, Hasher};
use ustr::Ustr;

pub const EMPTY_TAGS: SortedTags = SortedTags { values: Vec::new() };

/// Longest normalized tag key, in characters, that can be dropped. Datadog truncates
/// tags to 200 characters.
const MAX_DROP_KEY_CHARS: usize = 200;
const MAX_DROP_KEY_BYTES: usize = MAX_DROP_KEY_CHARS * 4;

/// Tag keys to drop from a metric's own tags. Keys are compared after
/// [`normalize_tag_key`], so `Website_ID` and `website!id` match `website_id`.
#[derive(Clone, Debug, Default)]
pub(crate) struct DropTagKeys {
    /// Normalized, sorted and deduplicated.
    keys: Vec<String>,
    max_len: usize,
}

impl DropTagKeys {
    pub(crate) fn new<S: AsRef<str>>(keys: &[S]) -> Self {
        let mut keys: Vec<String> = keys
            .iter()
            .map(|k| normalize_tag_key(k.as_ref()).collect::<String>())
            .filter(|k| !k.is_empty() && k.chars().count() <= MAX_DROP_KEY_CHARS)
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let max_len = keys.iter().map(String::len).max().unwrap_or(0);
        Self { keys, max_len }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Whether the tag `key[:value]` has one of the drop keys once the whole tag is
    /// normalized, as the intake does: its key is the part before the first `:` of the
    /// normalized tag. Does not allocate.
    pub(crate) fn matches(&self, key: &str, value: &str) -> bool {
        let sep = if value.is_empty() { "" } else { ":" };
        let tag = key.chars().chain(sep.chars()).chain(value.chars());
        let mut buf = [0u8; MAX_DROP_KEY_BYTES];
        let mut len = 0;
        for c in normalize(tag).take_while(|&c| c != ':') {
            let end = len + c.len_utf8();
            if end > self.max_len {
                return false;
            }
            c.encode_utf8(&mut buf[len..end]);
            len = end;
        }
        std::str::from_utf8(&buf[..len])
            .is_ok_and(|k| self.keys.binary_search_by(|p| p.as_str().cmp(k)).is_ok())
    }
}

/// Normalizes a tag key close to how Datadog normalizes the key of a `key:value` tag
/// (the Agent's `NormalizeTag`): lowercase, skip leading characters until the first
/// letter, turn characters other than letters, digits, `_`, `-`, `.` and `/` into `_` and
/// collapse runs of `_`. A trailing `_` is kept, as it is before the `:`. Stops at the
/// first `:`. Unicode letters and digits are kept. `-`, `.` and `/` stay significant,
/// so `website.id` and `website_id` are different keys.
/// Lowercasing uses Rust's `char::to_lowercase`, which may differ from Go for rare
/// characters.
pub fn normalize_tag_key(key: &str) -> impl Iterator<Item = char> + '_ {
    normalize(key.chars().chain(std::iter::once(':'))).take_while(|&c| c != ':')
}

fn normalize(chars: impl Iterator<Item = char>) -> impl Iterator<Item = char> {
    NormalizeTagKey {
        chars: chars.flat_map(char::to_lowercase),
        started: false,
        pending_underscore: false,
        buffered: None,
    }
}

struct NormalizeTagKey<I> {
    chars: I,
    started: bool,
    pending_underscore: bool,
    buffered: Option<char>,
}

impl<I: Iterator<Item = char>> Iterator for NormalizeTagKey<I> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        if let Some(c) = self.buffered.take() {
            return Some(c);
        }
        loop {
            let c = self.chars.next()?;
            let c = if c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':') {
                c
            } else {
                '_'
            };
            if !self.started {
                if c.is_alphabetic() {
                    self.started = true;
                    return Some(c);
                }
                continue;
            }
            if c == '_' {
                self.pending_underscore = true;
                continue;
            }
            if self.pending_underscore {
                self.pending_underscore = false;
                self.buffered = Some(c);
                return Some('_');
            }
            return Some(c);
        }
    }
}

// https://docs.datadoghq.com/developers/dogstatsd/datagram_shell?tab=metrics#dogstatsd-protocol-v13

/// Split input by the next pipe delimiter, returning the field and remaining input.
/// Returns (field, Some(remaining)) if pipe found, or (field, None) if no pipe.
fn next_field(input: &str) -> (&str, Option<&str>) {
    if let Some(idx) = input.find('|') {
        (&input[..idx], Some(&input[idx + 1..]))
    } else {
        (input, None)
    }
}

#[derive(Clone, Debug)]
pub enum MetricValue {
    /// Dogstatsd 'count' metric type, monotonically increasing counter
    Count(f64),
    /// Dogstatsd 'gauge' metric type, point-in-time value
    Gauge(f64),
    /// Dogstatsd 'distribution' metric type, histogram
    Distribution(DDSketch),
}

impl MetricValue {
    pub fn count(v: f64) -> MetricValue {
        MetricValue::Count(v)
    }

    pub fn gauge(v: f64) -> MetricValue {
        MetricValue::Gauge(v)
    }

    pub fn distribution(v: f64) -> MetricValue {
        let sketch = &mut DDSketch::default();
        sketch.insert(v);
        MetricValue::Distribution(sketch.to_owned())
    }
}

#[derive(Clone, Debug)]
pub struct SortedTags {
    // We sort tags. This is in feature parity with DogStatsD and also means
    // that we avoid storing the same context multiple times because users have
    // passed tags in different order through time.
    values: Vec<(Ustr, Ustr)>,
}

impl SortedTags {
    pub fn extend(&mut self, other: &SortedTags) {
        self.values.extend_from_slice(&other.values);
        self.values.dedup();
        self.values.sort_unstable();
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Removes tags whose key matches `keys`, whatever the value. Returns whether any
    /// tag was removed.
    pub(crate) fn remove_keys(&mut self, keys: &DropTagKeys) -> bool {
        let len = self.values.len();
        self.values.retain(|(k, v)| !keys.matches(k, v));
        self.values.len() != len
    }

    pub fn parse(tags_section: &str) -> Result<SortedTags, ParseError> {
        let total_tags = tags_section.bytes().filter(|&b| b == b',').count() + 1;
        let mut parsed_tags = Vec::with_capacity(total_tags);

        for part in tags_section.split(',').filter(|s| !s.is_empty()) {
            if let Some(i) = part.find(':') {
                // Avoid creating a new string via split_once
                let (k, v) = (&part[..i], &part[i + 1..]);
                parsed_tags.push((Ustr::from(k), Ustr::from(v)));
            } else {
                parsed_tags.push((Ustr::from(part), Ustr::from("")));
            }
        }

        parsed_tags.dedup();
        if parsed_tags.len() > constants::MAX_TAGS {
            return Err(ParseError::Raw(format!(
                "Too many tags, more than {c}",
                c = constants::MAX_TAGS
            )));
        }

        parsed_tags.sort_unstable();
        Ok(SortedTags {
            values: parsed_tags,
        })
    }

    pub fn to_chars(&self) -> Vec<Chars> {
        let mut tags_as_chars = Vec::new();
        for (k, v) in &self.values {
            if v.is_empty() {
                tags_as_chars.push(Chars::from(k.to_string()));
            } else {
                let mut a_tag = String::with_capacity(k.len() + v.len() + 1);
                a_tag.push_str(k);
                a_tag.push(':');
                a_tag.push_str(v);
                tags_as_chars.push(a_tag.into());
            }
        }
        tags_as_chars
    }

    pub fn to_strings(&self) -> Vec<String> {
        let mut tags_as_vec = Vec::new();
        for (k, v) in &self.values {
            if v.is_empty() {
                tags_as_vec.push(k.to_string());
            } else {
                let mut a_tag = String::with_capacity(k.len() + v.len() + 1);
                a_tag.push_str(k);
                a_tag.push(':');
                a_tag.push_str(v);
                tags_as_vec.push(a_tag);
            }
        }
        tags_as_vec
    }

    pub fn find_all(&self, tag_key: &str) -> Vec<&Ustr> {
        self.values
            .iter()
            .filter_map(|(k, v)| if k == tag_key { Some(v) } else { None })
            .collect()
    }

    pub(crate) fn to_resources(&self) -> Vec<datadog::Resource> {
        let mut resources = Vec::with_capacity(constants::MAX_TAGS);
        for (key, val) in &self.values {
            if key == "dd.internal.resource" {
                //anything coming in via dd.internal.resource:<value> has to be a key/value pair
                // (e.g., dd.internal.resource:key:value)
                if let Some(valid_name_kind) = val.split_once(':') {
                    let resource = datadog::Resource {
                        name: valid_name_kind.0.to_string(),
                        kind: valid_name_kind.1.to_string(),
                    };
                    resources.push(resource);
                }
            }
        }
        resources
    }
}

/// Representation of a dogstatsd Metric
///
/// For now this implementation covers only counters and gauges. We hope this is
/// enough to demonstrate the impact of this program's design goals.
#[derive(Clone, Debug)]
pub struct Metric {
    /// Name of the metric.
    ///
    /// Never more bytes than `constants::MAX_METRIC_NAME_BYTES`,
    /// enforced by construction. Note utf8 issues.
    pub name: Ustr,
    /// Values of the metric. A singular value may be either a floating point or
    /// a integer. Although undocumented we assume 64 bit. A single metric may
    /// encode multiple values a time in a message. There must be at least one
    /// value here, meaning that there is guaranteed to be a Some value in the
    /// 0th index.
    ///
    /// Parsing of the values to an integer type is deferred until the last
    /// moment.
    ///
    /// Never longer than `constants::MAX_VALUE_BYTES`. Note utf8 issues.
    pub value: MetricValue,
    /// Tags of the metric.
    ///
    /// The key is never longer than `constants::MAX_TAG_KEY_BYTES`, the value
    /// never more than `constants::MAX_TAG_VALUE_BYTES`. These are enforced by
    /// the parser. We assume here that tags are not sent in random order by the
    /// clien or that, if they are, the API will tidy that up. That is `a:1,b:2`
    /// is a different tagset from `b:2,a:1`.
    pub tags: Option<SortedTags>,

    /// ID given a name and tagset.
    pub id: u64,
    // Timestamp
    pub timestamp: i64,
}

impl Metric {
    pub fn new(
        name: Ustr,
        value: MetricValue,
        tags: Option<SortedTags>,
        timestamp: Option<i64>,
    ) -> Metric {
        #[allow(clippy::expect_used)]
        let parsed_timestamp = timestamp_to_bucket(timestamp.unwrap_or_else(|| {
            std::time::UNIX_EPOCH
                .elapsed()
                .expect("unable to poll clock, unrecoverable")
                .as_secs()
                .try_into()
                .unwrap_or_default()
        }));

        let id = id(name, &tags, parsed_timestamp);
        Metric {
            name,
            value,
            tags,
            id,
            timestamp: parsed_timestamp,
        }
    }
}

// Round down to the nearest 10 seconds
// to form a bucket of metric contexts aggregated per 10s
pub fn timestamp_to_bucket(timestamp: i64) -> i64 {
    #[allow(clippy::expect_used)]
    let now_seconds: i64 = std::time::UNIX_EPOCH
        .elapsed()
        .expect("unable to poll clock, unrecoverable")
        .as_secs()
        .try_into()
        .unwrap_or_default();
    if timestamp > now_seconds {
        return (now_seconds / 10) * 10;
    }
    (timestamp / 10) * 10
}

/// Parse a metric from given input.
///
/// This function parses a passed `&str` into a `Metric`. We assume that
/// `DogStatsD` metrics must be utf8 and are not ascii or some other encoding.
///
/// # Errors
///
/// This function will return with an error if the input violates any of the
/// limits in [`constants`]. Any non-viable input will be discarded.
/// example aj-test.increment:1|c|#user:aj-test from 127.0.0.1:50983
pub fn parse(input: &str) -> Result<Metric, ParseError> {
    // Parse mandatory fields: <name>:<value>|<type>
    let (name_and_value, remaining) = next_field(input);

    // Split name and value by ':'
    let (name, values) = name_and_value
        .split_once(':')
        .ok_or_else(|| ParseError::Raw(format!("Invalid metric format {input}")))?;

    if name.is_empty() || values.is_empty() {
        return Err(ParseError::Raw(format!("Invalid metric format {input}")));
    }

    // Extract type (next field is mandatory)
    let remaining =
        remaining.ok_or_else(|| ParseError::Raw(format!("Invalid metric format {input}")))?;
    let (metric_type, remaining) = next_field(remaining);

    if metric_type.is_empty() {
        return Err(ParseError::Raw(format!("Invalid metric format {input}")));
    }

    // Checked before the values, which are not numbers for sets.
    if matches!(metric_type, "h" | "s" | "ms") {
        return Err(ParseError::UnsupportedType(metric_type.to_string()));
    }

    let vals = parse_values(values)?;

    match metric_type {
        "c" | "g" | "d" => {}
        _ => {
            return Err(ParseError::Raw(format!(
                "Invalid metric type: {metric_type}"
            )));
        }
    };

    // Get current time once for use as fallback
    #[allow(clippy::expect_used)]
    let now: i64 = std::time::UNIX_EPOCH
        .elapsed()
        .expect("unable to poll clock, unrecoverable")
        .as_secs()
        .try_into()
        .unwrap_or_default();

    // Parse optional fields in any order
    let mut tags: Option<SortedTags> = None;
    let mut timestamp: Option<i64> = None;
    let mut sample_rate: Option<f64> = None;
    // container_id is parsed but currently unused
    let mut _container_id: Option<&str> = None;

    let mut current = remaining;
    while let Some(field_remaining) = current {
        let (field, next) = next_field(field_remaining);

        if field.is_empty() {
            current = next;
            continue;
        }

        // Match by prefix for position-flexible parsing
        if let Some(tags_str) = field.strip_prefix('#') {
            tags = Some(SortedTags::parse(tags_str)?);
        } else if let Some(ts_str) = field.strip_prefix('T') {
            if ts_str.is_empty() {
                return Err(ParseError::Raw("Empty timestamp field: T".to_string()));
            }
            let sec = ts_str
                .parse::<f64>()
                .map_err(|_| ParseError::Raw(format!("Invalid timestamp: T{}", ts_str)))?
                .round() as i64;
            timestamp = Some(sec);
        } else if let Some(sr_str) = field.strip_prefix('@') {
            sample_rate = Some(
                sr_str
                    .parse::<f64>()
                    .map_err(|_| ParseError::Raw(format!("Invalid sample rate: @{}", sr_str)))?,
            );
        } else if let Some(cid_str) = field.strip_prefix("c:") {
            _container_id = Some(cid_str);
        }
        // Ignore unknown fields for forward compatibility

        current = next;
    }

    // Gauges ignore the sample rate. So do timestamped counts, which are pre-aggregated points.
    let weight = if metric_type == "c" && timestamp.is_some() {
        1.0
    } else {
        sample_weight(sample_rate)
    };
    // Open question: do we allow dup tags?
    let metric_value = match metric_type {
        "c" => MetricValue::Count(vals.iter().sum::<f64>() * weight),
        "d" if weight == 1.0 => {
            let mut sketch = DDSketch::default();
            sketch.insert_many(&vals);
            MetricValue::Distribution(sketch)
        }
        "d" => MetricValue::Distribution(weighted_sketch(&vals, weight)),
        #[allow(clippy::expect_used)]
        _ => MetricValue::Gauge(*vals.last().expect("parse_values returns a value")),
    };

    let parsed_timestamp = timestamp_to_bucket(timestamp.unwrap_or(now));
    let name_ustr = Ustr::from(name);
    let metric_id = id(name_ustr, &tags, parsed_timestamp);

    Ok(Metric {
        name: name_ustr,
        value: metric_value,
        tags,
        id: metric_id,
        timestamp: parsed_timestamp,
    })
}

/// Parses the `:`-separated values of a packet such as `a:1:2:3|c`, skipping empty values
/// as the Agent does. Returns at least one value.
fn parse_values(values: &str) -> Result<Vec<f64>, ParseError> {
    let vals = values
        .split(':')
        .filter(|v| !v.is_empty())
        .map(|v| {
            v.parse::<f64>()
                .map_err(|e| ParseError::Raw(format!("Invalid value {e}")))
        })
        .collect::<Result<Vec<f64>, ParseError>>()?;
    if vals.is_empty() {
        return Err(ParseError::Raw("Missing value".to_string()));
    }
    Ok(vals)
}

/// Builds a sketch where each value stands for `weight` values. The bins and the count use the
/// truncated weight, and the sum uses the exact weight.
fn weighted_sketch(vals: &[f64], weight: f64) -> DDSketch {
    let mut sketch = DDSketch::default();
    let n = weight as u64;
    for v in vals {
        sketch.insert_n(*v, n);
    }
    let bins = sketch
        .bins()
        .iter()
        // Keys come from i16 bins, so the conversion is lossless.
        .map(|b| (b.key() as i16, b.count()))
        .collect::<Vec<_>>();
    DDSketch::from_raw_parts(
        bins,
        sketch.count(),
        sketch.min().unwrap_or_default(),
        sketch.max().unwrap_or_default(),
        vals.iter().sum::<f64>() * weight,
        sketch.avg().unwrap_or_default(),
    )
}

/// Returns how many values one sampled value stands for, `1 / sample_rate`. A missing rate, or
/// one outside (0, 1], counts as 1.
fn sample_weight(sample_rate: Option<f64>) -> f64 {
    match sample_rate {
        Some(rate) if rate > 0.0 && rate <= 1.0 => 1.0 / rate,
        _ => 1.0,
    }
}

/// Create an ID given a name and tagset.
///
/// This function constructs a hash of the name, the tagset and that hash is
/// identical no matter the internal order of the tagset. That is, we consider a
/// tagset like "a:1,b:2,c:3" to be idential to "b:2,c:3,a:1" to "c:3,a:1,b:2"
/// etc. This implies that we must sort the tagset after parsing it, which we
/// do. Duplicate tags are removed, so "a:1,a:1" will
/// hash to the same ID of "a:1".
///
/// Note also that because we take `Ustr` arguments its possible that we've
/// interned many possible combinations of a tagset, even if they are identical
/// from the point of view of this function.
#[inline]
#[must_use]
pub fn id(name: Ustr, tags: &Option<SortedTags>, timestamp: i64) -> u64 {
    let mut hasher = FnvHasher::default();

    name.hash(&mut hasher);
    timestamp.hash(&mut hasher);
    if let Some(tags_present) = tags {
        for kv in tags_present.values.iter() {
            kv.0.as_bytes().hash(&mut hasher);
            kv.1.as_bytes().hash(&mut hasher);
        }
    }
    hasher.finish()
}
// <METRIC_NAME>:<VALUE>:<VALUE>:<VALUE>|<TYPE>|@<SAMPLE_RATE>|#<TAG_KEY_1>:<TAG_VALUE_1>,
// <TAG_KEY_2>:<TAG_VALUE_2>,<TAG_NO_VALUE_3>|T<METRIC_TIMESTAMP>|c:<CONTAINER_ID>
//
// Types:
//  * c -- COUNT, allows packed values, summed
//  * g -- GAUGE, allows packed values, last one wins
//  * d -- DISTRIBUTION, allows packed values, each inserted into the sketch
//
// SAMPLE_RATE weights counts and distributions by 1 / SAMPLE_RATE.

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::{collection, option, strategy::Strategy, string::string_regex};
    use ustr::Ustr;

    use crate::metric::{
        DropTagKeys, MAX_DROP_KEY_CHARS, MetricValue, SortedTags, id, normalize_tag_key, parse,
        sample_weight, timestamp_to_bucket,
    };

    use super::ParseError;

    fn metric_name() -> impl Strategy<Value = String> {
        string_regex("[a-zA-Z0-9.-]{1,128}").unwrap()
    }

    fn metric_values() -> impl Strategy<Value = String> {
        string_regex("[0-9]+(:[0-9]){0,8}").unwrap()
    }

    fn metric_type() -> impl Strategy<Value = String> {
        string_regex("g|c").unwrap()
    }

    fn metric_tagset() -> impl Strategy<Value = Option<String>> {
        option::of(
            string_regex("[a-zA-Z]{1,64}:[a-zA-Z]{1,64}(,[a-zA-Z]{1,64}:[a-zA-Z]{1,64}){0,31}")
                .unwrap(),
        )
    }

    fn metric_tags() -> impl Strategy<Value = Vec<(String, String)>> {
        collection::vec(("[a-z]{1,8}", "[A-Z]{1,8}"), 0..32)
    }

    proptest::proptest! {
        // For any valid name, tags et al the parse routine is able to parse an
        // encoded metric line.
        #[test]
        fn parse_valid_inputs(
            name in metric_name(),
            values in metric_values(),
            mtype in metric_type(),
            tagset in metric_tagset()
        ) {
            let input = if let Some(ref tagset) = tagset {
                format!("{name}:{values}|{mtype}|#{tagset}")
            } else {
                format!("{name}:{values}|{mtype}")
            };
            let metric = parse(&input).unwrap();
            assert_eq!(name, metric.name.as_str());

            if let Some(tags) = tagset {
                let parsed_metric_tags : SortedTags = metric.tags.unwrap();
                assert_eq!(tags.split(',').count(), parsed_metric_tags.values.len());
                tags.split(',').for_each(|kv| {
                    let (original_key, original_value) = kv.split_once(':').unwrap();
                    let mut found = false;
                    for (k,v) in parsed_metric_tags.values.iter() {
                        // TODO not sure who to handle duplicate keys. To make the test pass, just find any match instead of first
                        if *k == Ustr::from(original_key) && *v == Ustr::from(original_value) {
                            found = true;
                        }
                    }
                    assert!(found);
                });
            } else {
                assert!(metric.tags.is_none());
            }

            // Values are checked by `parse_packed_values`.
            match (mtype.as_str(), metric.value) {
                ("c", MetricValue::Count(_)) | ("g", MetricValue::Gauge(_)) => {}
                (t, v) => panic!("type {t} parsed as {v:?}"),
            }
        }

        #[test]
        fn parse_missing_name_and_value(
            mtype in metric_type(),
            tagset in metric_tagset()
        ) {
            let input = if let Some(ref tagset) = tagset {
                format!("|{mtype}|#{tagset}")
            } else {
                format!("|{mtype}")
            };
            let result = parse(&input);

            assert_eq!(result.unwrap_err(),ParseError::Raw(format!("Invalid metric format {input}")));
        }

        #[test]
        fn parse_invalid_name_and_value_format(
            name in metric_name(),
            values in metric_values(),
            mtype in metric_type(),
            tagset in metric_tagset()
        ) {
            // If there is a ':' in the values we cannot distinguish where the
            // name and the first value are.
            let value = values.split(':').next().unwrap();
            let input = if let Some(ref tagset) = tagset {
                format!("{name}{value}|{mtype}|#{tagset}")
            } else {
                format!("{name}{value}|{mtype}")
            };
            let result = parse(&input);

            let verify = result.unwrap_err().to_string();
            assert!(verify.starts_with("parse failure: Invalid metric format "));
        }

        #[test]
        fn parse_unsupported_metric_type(
            name in metric_name(),
            values in metric_values(),
            mtype in "[abefijklmnopqrtuvwxyz]",
            tagset in metric_tagset()
        ) {
            let input = if let Some(ref tagset) = tagset {
                format!("{name}:{values}|{mtype}|#{tagset}")
            } else {
                format!("{name}:{values}|{mtype}")
            };
            let result = parse(&input);

            assert_eq!(
                result.unwrap_err(),
                ParseError::Raw(format!("Invalid metric type: {mtype}"))
            );
        }

        // The ID of a name, tagset is the same even if the tagset is in a
        // distinct order.
        // For any valid name, tags et al the parse routine is able to parse an
        // encoded metric line.
        #[test]
        fn id_consistent(name in metric_name(),
                         mut tags in metric_tags()) {
            let mut tagset1 = String::new();
            let mut tagset2 = String::new();
            let now = timestamp_to_bucket(std::time::UNIX_EPOCH.elapsed().expect("unable to poll clock, unrecoverable").as_secs().try_into().unwrap_or_default());

            for (k,v) in &tags {
                tagset1.push_str(k);
                tagset1.push(':');
                tagset1.push_str(v);
                tagset1.push(',');
            }
            tags.reverse();
            for (k,v) in &tags {
                tagset2.push_str(k);
                tagset2.push(':');
                tagset2.push_str(v);
                tagset2.push(',');
            }
            if !tags.is_empty() {
                tagset1.pop();
                tagset2.pop();
            }

            let id1 = id(Ustr::from(&name), &Some(SortedTags::parse(&tagset1).unwrap()), now);
            let id2 = id(Ustr::from(&name), &Some(SortedTags::parse(&tagset2).unwrap()), now);

            assert_eq!(id1, id2);
        }

        #[test]
        fn resources_key_val_order(tags in metric_tags()) {
            let sorted_tags = SortedTags { values: tags.into_iter()
                .map(|(kind, name)| (Ustr::from(&kind), Ustr::from(&name)))
                .collect()  };

            let resources = sorted_tags.to_resources();

            for (i, resource) in resources.iter().enumerate() {
                assert_eq!(resource.kind, sorted_tags.values[i].0);
                assert_eq!(resource.name, sorted_tags.values[i].1);
            }
        }
    }

    #[test]
    fn parse_too_many_tags() {
        // 101
        assert_eq!(
            parse(
                "foo:1|g|#a:1,b:2,c:3,d:4,e:5,f:6,g:7,h:8,i:9,j:10,k:11,l:12,m:13,n:14,o:15,p:16,q:17,r:18,s:19,t:20,u:21,v:22,w:23,x:24,y:25,z:26,aa:27,ab:28,ac:29,ad:30,ae:31,af:32,ag:33,ah:34,ai:35,aj:36,ak:37,al:38,am:39,an:40,ao:41,ap:42,aq:43,ar:44,as:45,at:46,au:47,av:48,aw:49,ax:50,ay:51,az:52,ba:53,bb:54,bc:55,bd:56,be:57,bf:58,bg:59,bh:60,bi:61,bj:62,bk:63,bl:64,bm:65,bn:66,bo:67,bp:68,bq:69,br:70,bs:71,bt:72,bu:73,bv:74,bw:75,bx:76,by:77,bz:78,ca:79,cb:80,cc:81,cd:82,ce:83,cf:84,cg:85,ch:86,ci:87,cj:88,ck:89,cl:90,cm:91,cn:92,co:93,cp:94,cq:95,cr:96,cs:97,ct:98,cu:99,cv:100,cw:101"
            ).unwrap_err(),
            ParseError::Raw("Too many tags, more than 100".to_string())
        );

        // 30
        assert!(parse("foo:1|g|#a:1,b:2,c:3,a:1,b:2,c:3,a:1,b:2,c:3,a:1,b:2,c:3,a:1,b:2,c:3,a:1,b:2,c:3,a:1,b:2,c:3,a:1,b:2,c:3,a:1,b:2,c:3,a:1,b:2,c:3").is_ok());
    }

    #[test]
    fn invalid_dogstatsd_no_panic() {
        assert!(parse("somerandomstring|c+a;slda").is_err());
    }

    #[test]
    fn parse_container_id() {
        assert!(parse("containerid.metric:0|c|#env:dev,client_transport:udp|c:0000000000000000000000000000000000000000000000000000000000000000").is_ok());
    }

    #[test]
    fn parse_tag_no_value() {
        let result = parse(
            "datadog.tracer.flush_triggered:1|c|#lang:go,lang_version:go1.22.10,_dd.origin:lambda,runtime-id:d66f501c-d09b-4d0d-970f-515235c4eb56,v1.65.1,service:aws.lambda,reason:scheduled",
        );
        assert!(result.is_ok());
        assert!(
            result
                .unwrap()
                .tags
                .unwrap()
                .values
                .iter()
                .any(|(k, v)| k == "v1.65.1" && v.is_empty())
        );
    }

    #[test]
    fn parse_tag_multi_column() {
        let result = parse("datadog.tracer.flush_triggered:1|c|#lang:go:and:something:else");
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap().tags.unwrap().values[0],
            (Ustr::from("lang"), Ustr::from("go:and:something:else"))
        );
    }

    #[test]
    fn parse_tracer_metric() {
        let input = "datadog.tracer.flush_duration:0.785551|ms|#lang:go,lang_version:go1.23.2,env:redacted_env,_dd.origin:lambda,runtime-id:redacted_runtime,tracer_version:v1.70.1,service:redacted_service,env:redacted_env,service:redacted_service,version:redacted_version";
        let expected_error = "ms".to_string();
        if let ParseError::UnsupportedType(actual_error) = parse(input).unwrap_err() {
            assert_eq!(actual_error, expected_error);
        } else {
            panic!("Expected UnsupportedType error");
        }
    }

    #[test]
    fn parse_metric_timestamp() {
        // Important to test that we round down to the nearest 10 seconds
        // for our buckets
        let input = "page.views:15|c|#env:dev|T1656581409";
        let metric = parse(input).unwrap();
        assert_eq!(metric.timestamp, 1656581400);
    }

    #[test]
    fn parse_decimal_metric_timestamp() {
        let input = "page.views:15|c|#env:dev|T1656581409.123";
        let metric = parse(input).unwrap();
        assert_eq!(metric.timestamp, 1656581400);
    }

    #[test]
    fn parse_metric_no_timestamp() {
        // *wince* this could be a race condition
        // we round the timestamp down to a 10s bucket and I want to test now
        // but if the timestamp rolls over to the next bucket time and the test
        // is somehow slower than 1s then the test will fail.
        // come bug me if I wrecked your CI run
        let input = "page.views:15|c|#env:dev";
        let metric = parse(input).unwrap();
        let now: i64 = std::time::UNIX_EPOCH
            .elapsed()
            .expect("unable to poll clock, unrecoverable")
            .as_secs()
            .try_into()
            .unwrap_or_default();
        assert_eq!(metric.timestamp, (now / 10) * 10);
    }

    #[test]
    fn sorting_tags() {
        let mut tags = SortedTags::parse("z:z0,b:b2,c:c3").unwrap();
        tags.extend(&SortedTags::parse("z1:z11,d:d4,e:e5,f:f6").unwrap());
        tags.extend(&SortedTags::parse("a:a1").unwrap());
        assert_eq!(tags.values.len(), 8);
        let first_element = tags.values.first().unwrap();
        assert_eq!(first_element.0, Ustr::from("a"));
        assert_eq!(first_element.1, Ustr::from("a1"));
    }

    #[test]
    fn sorted_tags_find_all() {
        let tags = SortedTags::parse("a,a:1,b:2,c:3").unwrap();
        assert_eq!(tags.find_all("a"), vec![&Ustr::from(""), &Ustr::from("1")]);
        assert_eq!(tags.find_all("b"), vec![&Ustr::from("2")]);
        assert_eq!(tags.find_all("c"), vec![&Ustr::from("3")]);
        assert_eq!(tags.find_all("d"), Vec::<&Ustr>::new());
    }

    #[test]
    fn parse_timestamp_before_tags() {
        // Test that timestamp can come before tags (position-flexible)
        let input = "ab.myVisitor:1|c|T1656581409|#env:dev,service:test";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "ab.myVisitor");
        if let MetricValue::Count(v) = metric.value {
            assert_eq!(v, 1.0);
        } else {
            panic!("Expected count metric");
        }
        assert_eq!(metric.timestamp, 1656581400); // rounded to 10s bucket
        assert!(metric.tags.is_some());
        let tags = metric.tags.unwrap();
        assert_eq!(tags.values.len(), 2);
    }

    #[test]
    fn parse_tags_before_timestamp() {
        // Test traditional order still works
        let input = "ab.myVisitor:1|c|#env:dev,service:test|T1656581409";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "ab.myVisitor");
        if let MetricValue::Count(v) = metric.value {
            assert_eq!(v, 1.0);
        } else {
            panic!("Expected count metric");
        }
        assert_eq!(metric.timestamp, 1656581400);
        assert!(metric.tags.is_some());
        let tags = metric.tags.unwrap();
        assert_eq!(tags.values.len(), 2);
    }

    #[test]
    fn parse_mixed_order_optional_fields() {
        // Test all optional fields in various orders
        let input = "test.metric:5|g|T1656581409|@0.5|#tag1:val1|c:container123";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        if let MetricValue::Gauge(v) = metric.value {
            assert_eq!(v, 5.0);
        } else {
            panic!("Expected gauge metric");
        }
        assert_eq!(metric.timestamp, 1656581400);
    }

    #[test]
    fn parse_sample_rate_with_tags() {
        // Test sample rate with tags in mixed order
        let input = "test.metric:10|c|@0.1|#env:prod";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        if let MetricValue::Count(v) = metric.value {
            assert_eq!(v, 100.0);
        } else {
            panic!("Expected count metric");
        }
        assert!(metric.tags.is_some());
    }

    #[test]
    fn parse_invalid_sample_rate_letters() {
        // Sample rate with letters should be rejected
        let input = "test.metric:10|c|@abc";
        let result = parse(input);
        assert!(result.is_err());
        match result {
            Err(ParseError::Raw(msg)) => {
                assert!(msg.contains("Invalid sample rate"));
            }
            _ => panic!("Expected ParseError::Raw for invalid sample rate"),
        }
    }

    #[test]
    fn parse_invalid_sample_rate_empty() {
        // Empty sample rate should be rejected
        let input = "test.metric:10|c|@";
        let result = parse(input);
        assert!(result.is_err());
        match result {
            Err(ParseError::Raw(msg)) => {
                assert!(msg.contains("Invalid sample rate"));
            }
            _ => panic!("Expected ParseError::Raw for empty sample rate"),
        }
    }

    #[test]
    fn parse_invalid_sample_rate_mixed() {
        // Sample rate with mixed letters and numbers should be rejected
        let input = "test.metric:10|c|@0.5abc";
        let result = parse(input);
        assert!(result.is_err());
        match result {
            Err(ParseError::Raw(msg)) => {
                assert!(msg.contains("Invalid sample rate"));
            }
            _ => panic!("Expected ParseError::Raw for invalid sample rate"),
        }
    }

    #[test]
    fn parse_unknown_field_ignored() {
        // Test that unknown fields are silently ignored (forward compatibility)
        let input = "test.metric:5|g|#tag:val|X123|Yunknown";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        if let MetricValue::Gauge(v) = metric.value {
            assert_eq!(v, 5.0);
        } else {
            panic!("Expected gauge metric");
        }
        assert!(metric.tags.is_some());
    }

    #[test]
    fn parse_empty_field_between_pipes() {
        // Test that empty fields between pipes are skipped
        let input = "test.metric:5|g||#tag:val||";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        if let MetricValue::Gauge(v) = metric.value {
            assert_eq!(v, 5.0);
        } else {
            panic!("Expected gauge metric");
        }
        assert!(metric.tags.is_some());
    }

    #[test]
    fn parse_empty_name() {
        // Test that empty metric name is rejected
        let input = ":5|g|#tag:val";
        assert!(parse(input).is_err());
    }

    #[test]
    fn parse_empty_value() {
        // Test that empty metric value is rejected
        let input = "test.metric:|g|#tag:val";
        assert!(parse(input).is_err());
    }

    #[test]
    fn parse_empty_type() {
        // Test that empty metric type is rejected
        let input = "test.metric:5||#tag:val";
        assert!(parse(input).is_err());
    }

    #[test]
    fn parse_only_mandatory_fields() {
        // Test parsing with only mandatory fields (no optional fields)
        let input = "test.metric:42|c";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        if let MetricValue::Count(v) = metric.value {
            assert_eq!(v, 42.0);
        } else {
            panic!("Expected count metric");
        }
        assert!(metric.tags.is_none());
    }

    #[test]
    fn parse_all_optional_fields_present() {
        // Test parsing with all optional fields in canonical order
        let input = "test.metric:7|g|@0.5|#env:prod,region:us|c:container123|T1656581409";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        if let MetricValue::Gauge(v) = metric.value {
            assert_eq!(v, 7.0);
        } else {
            panic!("Expected gauge metric");
        }
        assert_eq!(metric.timestamp, 1656581400);
        let tags = metric.tags.unwrap();
        assert_eq!(tags.values.len(), 2);
    }

    #[test]
    fn parse_reverse_order_all_fields() {
        // Test all fields in reverse order
        let input = "test.metric:7|g|c:container123|T1656581409|#env:prod|@0.5";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        if let MetricValue::Gauge(v) = metric.value {
            assert_eq!(v, 7.0);
        } else {
            panic!("Expected gauge metric");
        }
        assert_eq!(metric.timestamp, 1656581400);
        assert!(metric.tags.is_some());
    }

    #[test]
    fn parse_packed_values() {
        #[derive(Debug, PartialEq)]
        enum Parsed {
            Count(f64),
            Gauge(f64),
            // count, min, max and sum, which DDSketch stores exactly
            Sketch(u64, f64, f64, f64),
        }
        let cases = [
            ("m:5|c", Parsed::Count(5.0)),
            ("m:5:10:15|c", Parsed::Count(30.0)),
            ("m:5::10|c", Parsed::Count(15.0)),
            ("m:5:10:15|g", Parsed::Gauge(15.0)),
            ("m:7|d", Parsed::Sketch(1, 7.0, 7.0, 7.0)),
            ("m:1:2:3|d", Parsed::Sketch(3, 1.0, 3.0, 6.0)),
            ("m:10|c|@0.5", Parsed::Count(20.0)),
            ("m:10|c|@0.5|T1656581409", Parsed::Count(10.0)),
            ("m:1:2|c|@0.25", Parsed::Count(12.0)),
            ("m:5|g|@0.5", Parsed::Gauge(5.0)),
            ("m:3|d|@0.5", Parsed::Sketch(2, 3.0, 3.0, 6.0)),
            ("m:1:2|d|@0.5", Parsed::Sketch(4, 1.0, 2.0, 6.0)),
            // The count truncates 1 / 0.3 to 3; the sum uses 3.33 copies.
            (
                "m:4|d|@0.3",
                Parsed::Sketch(3, 4.0, 4.0, 13.333333333333334),
            ),
            // 1/93 as the Java client writes it, with six decimals.
            (
                "m:1|d|@0.010753",
                Parsed::Sketch(92, 1.0, 1.0, 92.99730307821073),
            ),
        ];
        for (input, expected) in cases {
            let parsed = match parse(input).unwrap().value {
                MetricValue::Count(v) => Parsed::Count(v),
                MetricValue::Gauge(v) => Parsed::Gauge(v),
                MetricValue::Distribution(d) => Parsed::Sketch(
                    d.count(),
                    d.min().unwrap(),
                    d.max().unwrap(),
                    d.sum().unwrap(),
                ),
            };
            assert_eq!(parsed, expected, "{input}");
        }
    }

    #[test]
    fn sample_weight_by_rate() {
        let cases = [
            (None, 1.0),
            (Some(1.0), 1.0),
            (Some(0.5), 2.0),
            (Some(0.1), 10.0),
            (Some(0.0), 1.0),
            (Some(-0.5), 1.0),
            (Some(1.5), 1.0),
            (Some(f64::INFINITY), 1.0),
            (Some(f64::NAN), 1.0),
        ];
        for (rate, expected) in cases {
            assert_eq!(sample_weight(rate), expected, "{rate:?}");
        }
    }

    #[test]
    fn parse_packed_values_invalid() {
        for input in ["m:5:x|c", "m::|c", "m:1:2:abc|d"] {
            assert!(parse(input).is_err(), "{input}");
        }
    }

    #[test]
    fn parse_invalid_timestamp_fallback() {
        // Test that invalid timestamp is rejected (not silently accepted)
        let input = "test.metric:5|g|Tinvalid";
        let result = parse(input);
        assert!(result.is_err());
        match result {
            Err(ParseError::Raw(msg)) => {
                assert!(msg.contains("Invalid timestamp"));
            }
            _ => panic!("Expected ParseError::Raw for invalid timestamp"),
        }
    }

    #[test]
    fn parse_invalid_timestamp_empty() {
        // Empty timestamp should be rejected
        let input = "test.metric:10|c|T";
        let result = parse(input);
        assert!(result.is_err());
        match result {
            Err(ParseError::Raw(msg)) => {
                assert!(msg.contains("Empty timestamp"));
            }
            _ => panic!("Expected ParseError::Raw for empty timestamp"),
        }
    }

    #[test]
    fn parse_invalid_timestamp_letters() {
        // Timestamp with letters should be rejected
        let input = "test.metric:10|c|Tabc";
        let result = parse(input);
        assert!(result.is_err());
        match result {
            Err(ParseError::Raw(msg)) => {
                assert!(msg.contains("Invalid timestamp"));
            }
            _ => panic!("Expected ParseError::Raw for invalid timestamp"),
        }
    }

    #[test]
    fn parse_invalid_timestamp_mixed() {
        // Timestamp with mixed letters and numbers should be rejected
        let input = "test.metric:10|c|T123abc";
        let result = parse(input);
        assert!(result.is_err());
        match result {
            Err(ParseError::Raw(msg)) => {
                assert!(msg.contains("Invalid timestamp"));
            }
            _ => panic!("Expected ParseError::Raw for invalid timestamp"),
        }
    }

    #[test]
    fn parse_sample_rate_negative() {
        // A negative sample rate is accepted and counts as unsampled
        let input = "test.metric:10|c|@-0.5";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        if let MetricValue::Count(v) = metric.value {
            assert_eq!(v, 10.0);
        } else {
            panic!("Expected count metric");
        }
    }

    #[test]
    fn parse_sample_rate_infinity() {
        // An infinite sample rate is accepted and counts as unsampled
        let input = "test.metric:10|c|@inf";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        if let MetricValue::Count(v) = metric.value {
            assert_eq!(v, 10.0);
        } else {
            panic!("Expected count metric");
        }
    }

    #[test]
    fn parse_timestamp_negative() {
        // Negative timestamps should be accepted (historical data)
        let input = "test.metric:10|c|T-100";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        // Timestamp should be bucketed to nearest 10s
        let expected = (-100 / 10) * 10;
        assert_eq!(metric.timestamp, expected);
    }

    #[test]
    fn parse_timestamp_zero() {
        // Zero timestamp (epoch) should be valid
        let input = "test.metric:10|c|T0";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        assert_eq!(metric.timestamp, 0);
    }

    #[test]
    fn parse_timestamp_infinity() {
        // Infinity as timestamp is accepted by f64 parser and rounds to i64::MAX
        let input = "test.metric:10|c|Tinf";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        // f64::INFINITY.round() as i64 results in i64::MAX
        // Bucketing should still work
        assert!(metric.timestamp > 0);
    }

    #[test]
    fn parse_invalid_sample_rate_with_valid_timestamp() {
        // Invalid sample rate should fail even with valid timestamp
        let input = "test.metric:10|c|@abc|T1234567890";
        let result = parse(input);
        assert!(result.is_err());
        match result {
            Err(ParseError::Raw(msg)) => {
                assert!(msg.contains("Invalid sample rate"));
            }
            _ => panic!("Expected ParseError::Raw for invalid sample rate"),
        }
    }

    #[test]
    fn parse_valid_sample_rate_with_invalid_timestamp() {
        // Invalid timestamp should fail even with valid sample rate
        let input = "test.metric:10|c|@0.5|Tabc";
        let result = parse(input);
        assert!(result.is_err());
        match result {
            Err(ParseError::Raw(msg)) => {
                assert!(msg.contains("Invalid timestamp"));
            }
            _ => panic!("Expected ParseError::Raw for invalid timestamp"),
        }
    }

    #[test]
    fn parse_sample_rate_before_timestamp() {
        // Sample rate before timestamp should work (order independent)
        let input = "test.metric:10|c|@0.5|T1234567890";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        assert_eq!(metric.timestamp, 1234567890);
    }

    #[test]
    fn parse_timestamp_before_sample_rate() {
        // Timestamp before sample rate should work (order independent)
        let input = "test.metric:10|c|T1234567890|@0.5";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        assert_eq!(metric.timestamp, 1234567890);
    }

    #[test]
    fn parse_sample_rate_with_tags_and_timestamp() {
        // All optional fields together in different orders
        let input = "test.metric:10|c|@0.1|#env:prod|T1234567890";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        assert_eq!(metric.timestamp, 1234567890);
        assert!(metric.tags.is_some());
    }

    #[test]
    fn parse_distribution_type() {
        // Test distribution metric type
        let input = "test.metric:99.5|d|#tag:val";
        let metric = parse(input).unwrap();
        assert_eq!(metric.name.as_str(), "test.metric");
        match metric.value {
            MetricValue::Distribution(sketch) => {
                assert!(sketch.min().is_some());
            }
            _ => panic!("Expected distribution metric"),
        }
    }

    #[test]
    fn normalize_tag_key_cases() {
        let cases = [
            ("website_id", "website_id"),
            ("Website_ID", "website_id"),
            ("website!id", "website_id"),
            (" website_id", "website_id"),
            ("website__id", "website_id"),
            ("website_id_", "website_id_"),
            ("website_id__", "website_id_"),
            ("_dd.runtime_family", "dd.runtime_family"),
            ("website.id", "website.id"),
            ("website-id", "website-id"),
            ("a/b", "a/b"),
            ("Ünïcode_Key", "ünïcode_key"),
            ("123", ""),
        ];
        for (key, expected) in cases {
            assert_eq!(
                normalize_tag_key(key).collect::<String>(),
                expected,
                "key {key:?}"
            );
        }
    }

    #[test]
    fn drop_tag_keys_matching() {
        let keys = DropTagKeys::new(&["website_id"]);
        let cases = [
            ("website_id:x", true),
            ("Website_ID:x", true),
            ("website!id:x", true),
            (" website_id:x", true),
            ("website_id", true),
            ("website_id:", true),
            ("website_id:a:b:c", true),
            ("1:website_id:theirs", true),
            (":website_id:theirs", true),
            ("website_id_:x", false),
            ("website_id!:x", false),
            ("website.id:x", false),
            ("website-id:x", false),
            ("website_ids:x", false),
            ("route:website_id", false),
            ("123", false),
        ];
        for (tag, dropped) in cases {
            let mut tags = SortedTags::parse(tag).unwrap();
            assert_eq!(tags.remove_keys(&keys), dropped, "tag {tag:?}");
        }

        let long_unicode_key = "é".repeat(MAX_DROP_KEY_CHARS);
        let other_keys = DropTagKeys::new(&["site_", long_unicode_key.as_str()]);
        let cases = [
            ("site_:x".to_string(), true),
            ("site:x".to_string(), false),
            (format!("{long_unicode_key}:x"), true),
        ];
        for (tag, dropped) in cases {
            let mut tags = SortedTags::parse(&tag).unwrap();
            assert_eq!(tags.remove_keys(&other_keys), dropped, "tag {tag:?}");
        }
    }

    #[test]
    fn remove_keys_drops_bare_and_empty_values_and_keeps_others() {
        let keys = DropTagKeys::new(&["Website_ID"]);
        for tags in [
            "website_id,route:a",
            "website_id:,route:a",
            "website_id:x,route:a",
        ] {
            let mut tags = SortedTags::parse(tags).unwrap();
            assert!(tags.remove_keys(&keys));
            assert_eq!(tags.to_strings(), vec!["route:a"]);
        }
        let mut tags = SortedTags::parse("route:a,team:b").unwrap();
        assert!(!tags.remove_keys(&keys));
        assert_eq!(tags.to_strings(), vec!["route:a", "team:b"]);
    }

    #[test]
    fn drop_tag_keys_ignores_empty_keys() {
        assert!(DropTagKeys::new(&["", " ", "123"]).is_empty());
    }
}
