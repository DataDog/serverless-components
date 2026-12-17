// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Auto multiline detection for tailed files, ported from the Go Agent's
//! `pkg/logs/internal/decoder/preprocessor` with its settings. Each line goes through multi-line
//! JSON aggregation, then Go stack trace aggregation, then a labeler: user samples, the JSON
//! detector (a JSON object line stands alone) and the timestamp detector (tokenizer + token
//! graph over the first bytes) decide whether a line starts a group, stands alone, or joins the
//! open group. Groups are joined with a literal `\n` (backslash, n), flush on the next start or
//! alone line, or once nothing was added for the aggregation timeout. Each output is trimmed.
//! With `DD_LOGS_CONFIG_AUTO_MULTI_LINE_DETECTION=false` every line is its own log.
//! Not ported: the legacy (v1) detector and truncation of lines over the max message size.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::bytes::Regex;
use serde::Deserialize;
use tracing::debug;

use crate::json_aggregator::{JsonAggregator, JsonOutput};
use crate::metrics::parse_bool;
use crate::stack_trace::{StackTraceAggregator, Trace};

pub const ESCAPED_LINE_FEED: &[u8] = b"\\n";
/// Go's `logs_config.max_message_size_bytes`.
const MAX_MESSAGE_SIZE: usize = 900_000;
const MINIMUM_TOKEN_LENGTH: usize = 8;
/// Go's default match threshold for a user sample.
const SAMPLE_MATCH_THRESHOLD: f64 = 0.75;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Label {
    StartGroup,
    NoAggregate,
    Aggregate,
}

/// A user sample: a token sample or a regex, and the label it gives.
#[derive(Debug)]
struct Sample {
    matcher: Matcher,
    label: Label,
}

#[derive(Debug)]
enum Matcher {
    Tokens(Vec<u8>, f64),
    Regex(Regex),
}

/// The `logs_config.auto_multi_line*` settings.
#[derive(Debug)]
pub struct Settings {
    auto: bool,
    json_aggregation: bool,
    tag_aggregated_json: bool,
    go_stack_traces: bool,
    tag_multi_line: bool,
    json_detection: bool,
    /// The timestamp detector's threshold, when it is on.
    datetime_threshold: Option<f64>,
    /// 0 is no limit.
    tokenizer_max_bytes: usize,
    samples: Vec<Sample>,
    flush_timeout: Duration,
}

/// Go's `GetBool` on an env var: unset or empty is the default, a bad value is false.
fn env_bool(get: &impl Fn(&str) -> Option<String>, key: &str, default: bool) -> bool {
    match get(key).filter(|v| !v.is_empty()) {
        Some(v) => parse_bool(Some(&v)),
        None => default,
    }
}

/// Go's `GetInt`/`GetFloat64` on an env var: unset or empty is the default, a bad value is 0.
fn env_num<T: std::str::FromStr + Default>(
    get: &impl Fn(&str) -> Option<String>,
    key: &str,
    default: T,
) -> T {
    match get(key).filter(|v| !v.is_empty()) {
        Some(v) => v.parse().unwrap_or_default(),
        None => default,
    }
}

impl Settings {
    pub fn from_env(get: &impl Fn(&str) -> Option<String>) -> Self {
        let key = |k: &str| format!("DD_LOGS_CONFIG_AUTO_MULTI_LINE_{k}");
        let auto = env_bool(get, "DD_LOGS_CONFIG_AUTO_MULTI_LINE_DETECTION", true)
            || env_bool(
                get,
                "DD_LOGS_CONFIG_EXPERIMENTAL_AUTO_MULTI_LINE_DETECTION",
                false,
            );
        let legacy = env_bool(
            get,
            "DD_LOGS_CONFIG_FORCE_AUTO_MULTI_LINE_DETECTION_V1",
            false,
        ) || ["SAMPLE_SIZE", "MATCH_THRESHOLD", "MATCH_TIMEOUT"]
            .iter()
            .any(|k| get(&key(&format!("DEFAULT_{k}"))).is_some_and(|v| !v.is_empty()));
        if auto && legacy {
            debug!("datadog-init: legacy auto multiline detection is not supported");
        }
        let parsers = get(&key("STACK_TRACE_PARSERS"));
        Self {
            auto,
            json_aggregation: env_bool(get, &key("ENABLE_JSON_AGGREGATION"), true),
            tag_aggregated_json: env_bool(get, &key("TAG_AGGREGATED_JSON"), false),
            go_stack_traces: parsers
                .as_deref()
                .is_none_or(|p| p.split_whitespace().any(|n| n == "go")),
            tag_multi_line: env_bool(get, "DD_LOGS_CONFIG_TAG_MULTI_LINE_LOGS", true),
            json_detection: env_bool(get, &key("ENABLE_JSON_DETECTION"), true),
            datetime_threshold: env_bool(get, &key("ENABLE_DATETIME_DETECTION"), true)
                .then(|| env_num(get, &key("TIMESTAMP_DETECTOR_MATCH_THRESHOLD"), 0.5)),
            tokenizer_max_bytes: usize::try_from(env_num::<i64>(
                get,
                &key("TOKENIZER_MAX_INPUT_BYTES"),
                60,
            ))
            .unwrap_or_default(),
            samples: samples(
                get(&key("DETECTION_CUSTOM_SAMPLES")).as_deref(),
                get(&key("EXTRA_PATTERNS")).as_deref(),
            ),
            flush_timeout: Duration::from_millis(
                u64::try_from(env_num::<i64>(
                    get,
                    "DD_LOGS_CONFIG_AGGREGATION_TIMEOUT",
                    1000,
                ))
                .unwrap_or_default(),
            ),
        }
    }
}

#[derive(Deserialize)]
struct RawSample {
    #[serde(default)]
    sample: String,
    match_threshold: Option<f64>,
    #[serde(default)]
    regex: String,
    label: Option<String>,
}

/// Go's `NewUserSamples`: the JSON list of custom samples, then each extra pattern as a regex
/// sample. Invalid entries are skipped; a list that doesn't parse gives no custom samples.
fn samples(custom: Option<&str>, extra_patterns: Option<&str>) -> Vec<Sample> {
    let mut raw: Vec<RawSample> = custom
        .filter(|c| !c.is_empty())
        .and_then(|c| {
            serde_json::from_str(c)
                .inspect_err(|e| debug!("datadog-init: bad custom multiline samples: {e}"))
                .ok()
        })
        .unwrap_or_default();
    raw.extend(
        extra_patterns
            .unwrap_or_default()
            .split_whitespace()
            .map(|p| RawSample {
                sample: String::new(),
                match_threshold: None,
                regex: p.to_string(),
                label: None,
            }),
    );
    raw.into_iter()
        .filter_map(|r| {
            let matcher = if !r.sample.is_empty() {
                let threshold = r.match_threshold.unwrap_or(SAMPLE_MATCH_THRESHOLD);
                if threshold <= 0.0 || threshold > 1.0 {
                    return None;
                }
                Matcher::Tokens(tokenize(r.sample.as_bytes()), threshold)
            } else if !r.regex.is_empty() {
                Matcher::Regex(Regex::new(&format!("^{}", r.regex)).ok()?)
            } else {
                return None;
            };
            let label = match r.label.as_deref() {
                None | Some("start_group") => Label::StartGroup,
                Some("no_aggregate") => Label::NoAggregate,
                Some("aggregate") => Label::Aggregate,
                Some(_) => return None,
            };
            Some(Sample { matcher, label })
        })
        .collect()
}

/// Go's `tokenizer.IsMatch`: the first `min(len)` tokens agree at least `round(threshold * n)`
/// times.
fn is_match(a: &[u8], b: &[u8], threshold: f64) -> bool {
    let count = a.len().min(b.len());
    if count == 0 {
        return a.len() == b.len();
    }
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let required = (threshold * count as f64).round() as i64;
    let matches = a.iter().zip(b).filter(|(x, y)| x == y).count();
    required <= 0 || i64::try_from(matches).is_ok_and(|m| m >= required)
}

impl Settings {
    /// Go's labeler: user samples, then the JSON detector, then the timestamp detector.
    fn label(&self, line: &[u8]) -> Label {
        static JSON: LazyLock<Option<Regex>> =
            LazyLock::new(|| Regex::new(r#"^\s*\{\s*["}]"#).ok());
        let cap = match self.tokenizer_max_bytes {
            0 => line.len(),
            n => line.len().min(n),
        };
        let tokens = tokenize(&line[..cap]);
        for s in &self.samples {
            let hit = match &s.matcher {
                Matcher::Regex(re) => re.is_match(line),
                Matcher::Tokens(sample, threshold) => is_match(sample, &tokens, *threshold),
            };
            if hit {
                return s.label;
            }
        }
        if self.json_detection && JSON.as_ref().is_some_and(|re| re.is_match(line)) {
            return Label::NoAggregate;
        }
        match self.datetime_threshold {
            Some(t) if TOKEN_GRAPH.match_probability(&tokens) > t => Label::StartGroup,
            _ => Label::Aggregate,
        }
    }
}

/// A log out of the pipeline, with the tags Go adds to it (`multiline:...`).
#[derive(Debug, PartialEq, Eq)]
pub struct Log {
    pub content: Vec<u8>,
    pub tags: Vec<&'static str>,
}

/// A line between stages: `multi_line` once an earlier stage combined it.
struct Msg {
    content: Vec<u8>,
    multi_line: bool,
    tags: Vec<&'static str>,
}

impl AsRef<[u8]> for Msg {
    fn as_ref(&self) -> &[u8] {
        &self.content
    }
}

impl Msg {
    fn line(content: Vec<u8>) -> Self {
        Self {
            content,
            multi_line: false,
            tags: Vec::new(),
        }
    }
}

/// One file's multiline pipeline. Feed lines with [`Pipeline::push`]; call
/// [`Pipeline::flush_due`] regularly.
pub struct Pipeline {
    settings: Arc<Settings>,
    json: Option<JsonAggregator>,
    stack: Option<StackTraceAggregator<Msg>>,
    bucket: Vec<Msg>,
    bucket_len: usize,
    last_push: Option<Instant>,
}

impl Pipeline {
    pub fn new(settings: Arc<Settings>) -> Self {
        let json = (settings.auto && settings.json_aggregation)
            .then(|| JsonAggregator::new(MAX_MESSAGE_SIZE));
        let stack = (settings.auto && settings.go_stack_traces)
            .then(|| StackTraceAggregator::new(MAX_MESSAGE_SIZE));
        Self {
            settings,
            json,
            stack,
            bucket: Vec::new(),
            bucket_len: 0,
            last_push: None,
        }
    }

    /// Adds a line (without its `\n`) and returns the logs it completes.
    pub fn push(&mut self, line: Vec<u8>, now: Instant) -> Vec<Log> {
        self.last_push = Some(now);
        let msgs = match self.json.as_mut() {
            None => vec![Msg::line(line)],
            Some(json) => match json.process(line) {
                JsonOutput::Lines(lines) => lines.into_iter().map(Msg::line).collect(),
                JsonOutput::Aggregated(content) => vec![Msg {
                    content,
                    multi_line: false,
                    tags: if self.settings.tag_aggregated_json {
                        vec!["aggregated_json:true"]
                    } else {
                        Vec::new()
                    },
                }],
            },
        };
        let mut out = Vec::new();
        for m in msgs {
            self.stack_stage(m, &mut out);
        }
        out
    }

    /// Everything buffered, once nothing was added for the aggregation timeout.
    pub fn flush_due(&mut self, now: Instant) -> Vec<Log> {
        let due = self
            .last_push
            .is_some_and(|t| now.duration_since(t) >= self.settings.flush_timeout);
        if due { self.flush() } else { Vec::new() }
    }

    /// Everything buffered, stage by stage.
    pub fn flush(&mut self) -> Vec<Log> {
        let mut out = Vec::new();
        let pending = self.json.as_mut().map(JsonAggregator::flush);
        for line in pending.unwrap_or_default() {
            self.stack_stage(Msg::line(line), &mut out);
        }
        let traces = self.stack.as_mut().map(StackTraceAggregator::flush);
        for t in traces.unwrap_or_default() {
            self.label_stage(self.trace_msg(t), &mut out);
        }
        out.extend(self.flush_bucket());
        out
    }

    fn trace_msg(&self, t: Trace<Msg>) -> Msg {
        match t {
            Trace::Line(m) => m,
            Trace::Combined(content) => Msg {
                content,
                multi_line: true,
                tags: if self.settings.tag_multi_line {
                    vec!["multiline:go_stack"]
                } else {
                    Vec::new()
                },
            },
        }
    }

    fn stack_stage(&mut self, m: Msg, out: &mut Vec<Log>) {
        let traces = match self.stack.as_mut() {
            Some(stack) => stack.process(m),
            None => vec![Trace::Line(m)],
        };
        for t in traces {
            self.label_stage(self.trace_msg(t), out);
        }
    }

    /// Go's `combiningAggregator`, after labeling.
    fn label_stage(&mut self, m: Msg, out: &mut Vec<Log>) {
        let label = if m.multi_line || !self.settings.auto {
            Label::NoAggregate
        } else if m.content.is_empty() {
            Label::Aggregate
        } else {
            self.settings.label(&m.content)
        };
        match label {
            Label::NoAggregate => {
                out.extend(self.flush_bucket());
                out.push(single(m));
            }
            Label::Aggregate if self.bucket.is_empty() => out.push(single(m)),
            Label::StartGroup => {
                out.extend(self.flush_bucket());
                // The raw line counts its newline.
                let at_limit = m.content.len() + 1 >= MAX_MESSAGE_SIZE;
                self.add(m);
                if at_limit {
                    out.extend(self.flush_bucket());
                }
            }
            Label::Aggregate => {
                if self.bucket_len + ESCAPED_LINE_FEED.len() + m.content.len() >= MAX_MESSAGE_SIZE {
                    self.bucket_len = 0;
                    out.extend(std::mem::take(&mut self.bucket).into_iter().map(single));
                    out.push(single(m));
                } else {
                    self.add(m);
                }
            }
        }
    }

    fn add(&mut self, m: Msg) {
        if !self.bucket.is_empty() {
            self.bucket_len += ESCAPED_LINE_FEED.len();
        }
        self.bucket_len += m.content.len();
        self.bucket.push(m);
    }

    fn flush_bucket(&mut self) -> Option<Log> {
        self.bucket_len = 0;
        let lines = std::mem::take(&mut self.bucket);
        let parts: Vec<&[u8]> = lines.iter().map(|m| m.content.as_slice()).collect();
        let content = parts.join(ESCAPED_LINE_FEED);
        let mut lines = lines.into_iter();
        let mut tags = lines.next()?.tags;
        if lines.len() > 0 && self.settings.tag_multi_line {
            tags.push("multiline:auto_multiline");
        }
        Some(Log {
            content: content.trim_ascii().to_vec(),
            tags,
        })
    }
}

fn single(m: Msg) -> Log {
    Log {
        content: m.content.trim_ascii().to_vec(),
        tags: m.tags,
    }
}

// Tokens, numbered as in Go's pkg/logs/tokenizer.
const SPACE: u8 = 0;
const D1: u8 = 29;
const C1: u8 = 39;
const MONTH: u8 = 49;
const DAY: u8 = 50;
const APM: u8 = 51;
const ZONE: u8 = 52;
const T: u8 = 53;
const WARN: u8 = 54;
const FATAL: u8 = 55;
const ERROR: u8 = 56;
const PANIC: u8 = 57;
const ALERT: u8 = 58;
const SEVERE: u8 = 59;
const CRITICAL: u8 = 60;
const EMERGENCY: u8 = 61;
const EXCEPTION: u8 = 62;
const CRASH: u8 = 63;
const FAILURE: u8 = 64;
const DEADLOCK: u8 = 65;
const TIMEOUT: u8 = 66;
const IPV4: u8 = 67;
const END: usize = 68;
const MAX_RUN: usize = 10;
const SPECIAL_CHARS: &[u8] = b":;-_/\\.,'\"`~*+=(){}[]&!@#$%^";

fn byte_class(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => D1,
        b' ' | b'\t' | b'\n' | b'\r' => SPACE,
        _ => SPECIAL_CHARS
            .iter()
            .position(|&c| c == b)
            .and_then(|i| u8::try_from(i + 1).ok())
            .unwrap_or(C1),
    }
}

/// Go's `getSpecialToken`: keywords, compared with every byte's 0x20 bit cleared.
fn special_token(run: &[u8]) -> Option<u8> {
    const WORDS: &[(&str, u8)] = &[
        ("Z", ZONE),
        ("T", T),
        ("AM", APM),
        ("PM", APM),
        ("JAN", MONTH),
        ("FEB", MONTH),
        ("MAR", MONTH),
        ("APR", MONTH),
        ("MAY", MONTH),
        ("JUN", MONTH),
        ("JUL", MONTH),
        ("AUG", MONTH),
        ("SEP", MONTH),
        ("OCT", MONTH),
        ("NOV", MONTH),
        ("DEC", MONTH),
        ("MON", DAY),
        ("TUE", DAY),
        ("WED", DAY),
        ("THU", DAY),
        ("FRI", DAY),
        ("SAT", DAY),
        ("SUN", DAY),
        ("UTC", ZONE),
        ("GMT", ZONE),
        ("EST", ZONE),
        ("EDT", ZONE),
        ("CST", ZONE),
        ("CDT", ZONE),
        ("MST", ZONE),
        ("MDT", ZONE),
        ("PST", ZONE),
        ("PDT", ZONE),
        ("JST", ZONE),
        ("KST", ZONE),
        ("IST", ZONE),
        ("MSK", ZONE),
        ("CET", ZONE),
        ("BST", ZONE),
        ("HST", ZONE),
        ("HDT", ZONE),
        ("NST", ZONE),
        ("NDT", ZONE),
        ("CEST", ZONE),
        ("NZST", ZONE),
        ("NZDT", ZONE),
        ("ACST", ZONE),
        ("ACDT", ZONE),
        ("AEST", ZONE),
        ("AEDT", ZONE),
        ("AWST", ZONE),
        ("AWDT", ZONE),
        ("AKST", ZONE),
        ("AKDT", ZONE),
        ("CHST", ZONE),
        ("CHDT", ZONE),
        ("WARN", WARN),
        ("CRIT", CRITICAL),
        ("FATAL", FATAL),
        ("ERROR", ERROR),
        ("PANIC", PANIC),
        ("ALERT", ALERT),
        ("EMERG", EMERGENCY),
        ("CRASH", CRASH),
        ("SEVERE", SEVERE),
        ("FAILED", FAILURE),
        ("WARNING", WARN),
        ("CRASHED", CRASH),
        ("FAILURE", FAILURE),
        ("TIMEOUT", TIMEOUT),
        ("CRITICAL", CRITICAL),
        ("DEADLOCK", DEADLOCK),
        ("EMERGENCY", EMERGENCY),
        ("EXCEPTION", EXCEPTION),
    ];
    WORDS.iter().find_map(|(w, tok)| {
        (w.len() == run.len() && w.bytes().zip(run).all(|(a, &b)| a == b & !0x20)).then_some(*tok)
    })
}

/// Go's `Tokenizer.Tokenize`: runs of one byte class, digit and character runs sized up to 10,
/// keywords promoted, and `D.D.D.D` (1–3 digits each) collapsed to one IPv4 token.
fn tokenize(input: &[u8]) -> Vec<u8> {
    let mut tokens: Vec<u8> = Vec::new();
    let mut starts: Vec<usize> = Vec::new();
    let mut emit = |class: u8, start: usize, end: usize| {
        let run = &input[start..end];
        if class == C1
            && let Some(tok) = special_token(run)
        {
            tokens.push(tok);
            starts.push(start);
            return;
        }
        starts.push(start);
        if class == C1 || class == D1 {
            let size = u8::try_from(run.len().min(MAX_RUN) - 1).unwrap_or_default();
            tokens.push(class + size);
            if class == D1 && run.len() <= 3 {
                collapse_ipv4(&mut tokens, &mut starts);
            }
            return;
        }
        tokens.push(class);
    };
    let Some(&first) = input.first() else {
        return Vec::new();
    };
    let mut start = 0;
    let mut last = byte_class(first);
    for (i, &b) in input.iter().enumerate().skip(1) {
        let class = byte_class(b);
        if class != last {
            emit(last, start, i);
            start = i;
            last = class;
        }
    }
    emit(last, start, input.len());
    tokens
}

fn collapse_ipv4(tokens: &mut Vec<u8>, starts: &mut Vec<usize>) {
    const PERIOD: u8 = 7;
    let n = tokens.len();
    if n < 7 {
        return;
    }
    let ts = &tokens[n - 7..];
    let idx = &starts[n - 7..];
    let octet = |t: u8| (D1..D1 + 3).contains(&t);
    if ts[1] != PERIOD || ts[3] != PERIOD || ts[5] != PERIOD {
        return;
    }
    if !octet(ts[0]) || !octet(ts[2]) || !octet(ts[4]) {
        return;
    }
    if idx[2] != idx[1] + 1 || idx[4] != idx[3] + 1 || idx[6] != idx[5] + 1 {
        return;
    }
    tokens.truncate(n - 6);
    starts.truncate(n - 6);
    tokens[n - 7] = IPV4;
}

/// Go's `knownTimestampFormats`.
const KNOWN_TIMESTAMPS: &[&str] = &[
    "2024-03-28T13:45:30.123456Z",
    "28/Mar/2024:13:45:30",
    "Sun, 28 Mar 2024 13:45:30",
    "2024-03-28 13:45:30",
    "2024-03-28 13:45:30,123",
    "02 Jan 06 15:04 MST",
    "2024-03-28T14:33:53.743350Z",
    "2024-03-28T15:19:38.578639+00:00",
    "2024-03-28 15:44:53",
    "2024-08-20'T'13:20:10*633+0000",
    "2024 Mar 03 05:12:41.211 PDT",
    "Jan 21 18:20:11 +0000 2024",
    "19/Apr/2024:06:36:15",
    "Dec 2, 2024 2:39:58 AM",
    "Jun 09 2024 15:28:14",
    "Apr 20 00:00:35 2010",
    "Sep 28 19:00:00 +0000",
    "Mar 16 08:12:04",
    "Jul 1 09:00:55",
    "2024-10-14T22:11:20+0000",
    "2024-07-01T14:59:55.711",
    "2024-07-01T14:59:55.711Z",
    "2024-08-19 12:17:55-0400",
    "2024-06-26 02:31:29,573",
    "2024/04/12*19:37:50",
    "2024 Apr 13 22:08:13.211*PDT",
    "2024 Mar 10 01:44:20.392",
    "2024-03-10 14:30:12,655+0000",
    "2024-02-27 15:35:20.311",
    "2024-07-22'T'16:28:55.444",
    "2024-11-22'T'10:10:15.455",
    "2024-02-11'T'18:31:44",
    "2024-10-30*02:47:33:899",
    "2024-07-04*13:23:55",
    "24-02-11 16:47:35,985 +0000",
    "24-06-26 02:31:29,573",
    "24-04-19 12:00:17",
    "06/01/24 04:11:05",
    "08/10/24*13:33:56",
    "11/24/2024*05:13:11",
    "05/09/2024*08:22:14*612",
    "04/23/24 04:34:22 +0000",
    "2024/04/25 14:57:42",
    "11:42:35.173",
    "11:42:35,173",
    "23/Apr 11:42:35,173",
    "23/Apr/2024:11:42:35",
    "23/Apr/2024 11:42:35",
    "23-Apr-2024 11:42:35",
    "23-Apr-2024 11:42:35.883",
    "23 Apr 2024 11:42:35",
    "23 Apr 2024 10:32:35*311",
    "8/5/2024 3:31:18 AM:234",
    "9/28/2024 2:23:15 PM",
    "2023-03.28T14-33:53-7430Z",
    "2017-05-16_13:53:08",
];

static TOKEN_GRAPH: LazyLock<TokenGraph> = LazyLock::new(|| {
    let mut adjacent = vec![[false; END]; END];
    for format in KNOWN_TIMESTAMPS {
        let tokens = tokenize(format.as_bytes());
        for pair in tokens.windows(2) {
            adjacent[usize::from(pair[0])][usize::from(pair[1])] = true;
        }
    }
    TokenGraph { adjacent }
});

/// Go's `TokenGraph`: which token follows which in the known timestamp formats.
struct TokenGraph {
    adjacent: Vec<[bool; END]>,
}

impl TokenGraph {
    /// Go's `MatchProbability`: the best average of +1 (known transition) / -1 over a
    /// contiguous run of transitions (Kadane), or 0 when the input or run is too short.
    fn match_probability(&self, ts: &[u8]) -> f64 {
        if ts.len() < MINIMUM_TOKEN_LENGTH {
            return 0.0;
        }
        let score = |i: usize| -> i64 {
            if self.adjacent[usize::from(ts[i])][usize::from(ts[i + 1])] {
                1
            } else {
                -1
            }
        };
        let length = ts.len() - 1;
        let mut max_sum = score(0);
        let mut current = max_sum;
        let (mut start, mut end, mut temp_start) = (0usize, 0usize, 0usize);
        for i in 1..length {
            let v = score(i);
            if v > current + v {
                current = v;
                temp_start = i;
            } else {
                current += v;
            }
            if current > max_sum {
                max_sum = current;
                start = temp_start;
                end = i;
            }
        }
        end += 1;
        if end - start < MINIMUM_TOKEN_LENGTH {
            return 0.0;
        }
        #[allow(clippy::cast_precision_loss)]
        let avg = max_sum as f64 / (end - start) as f64;
        avg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(env: &[(&str, &str)]) -> Settings {
        Settings::from_env(&|k: &str| {
            env.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_string())
        })
    }

    #[test]
    fn labels_lines() {
        let samples = r#"[{"regex":"BEGIN"},{"sample":"zz 12 aa","label":"no_aggregate"},
            {"regex":"(","label":"aggregate"},{"regex":"X","label":"bogus"},
            {"sample":"y","match_threshold":2}]"#;
        let env = [
            (
                "DD_LOGS_CONFIG_AUTO_MULTI_LINE_DETECTION_CUSTOM_SAMPLES",
                samples,
            ),
            (
                "DD_LOGS_CONFIG_AUTO_MULTI_LINE_EXTRA_PATTERNS",
                "EXTRA \\d+x",
            ),
        ];
        let no_datetime = [(
            "DD_LOGS_CONFIG_AUTO_MULTI_LINE_ENABLE_DATETIME_DETECTION",
            "false",
        )];
        let no_json = [(
            "DD_LOGS_CONFIG_AUTO_MULTI_LINE_ENABLE_JSON_DETECTION",
            "false",
        )];
        let cases: [(&[(&str, &str)], &str, Label); 15] = [
            (
                &[],
                "2024-01-01 10:00:00 ERROR file-trace",
                Label::StartGroup,
            ),
            (
                &[],
                "2024-03-28T13:45:30.123456Z starting",
                Label::StartGroup,
            ),
            (&[], "Jan 21 18:20:11 +0000 2024 hello", Label::StartGroup),
            (&[], "28/Mar/2024:13:45:30 GET /", Label::StartGroup),
            (&[], "  at a.b(c)", Label::Aggregate),
            (&[], "file-appended secret-42", Label::Aggregate),
            (&[], "12:30:2017", Label::Aggregate),
            (&[], "{\"level\":\"info\"}", Label::NoAggregate),
            (&[], "  {}", Label::NoAggregate),
            (&env, "BEGIN here", Label::StartGroup),
            (&env, "ab 99 cd", Label::NoAggregate),
            (&env, "12x", Label::StartGroup),
            (&env, "  at a.b(c)", Label::Aggregate),
            (
                &no_datetime,
                "2024-01-01 10:00:00 ERROR x",
                Label::Aggregate,
            ),
            (&no_json, "{\"level\":\"info\"}", Label::Aggregate),
        ];
        for (env, line, want) in cases {
            assert_eq!(settings(env).label(line.as_bytes()), want, "{line:?}");
        }
        assert_eq!(settings(&env).samples.len(), 4);
    }

    #[test]
    fn matches_tokens_like_go() {
        let cases: [(&[u8], &[u8], f64, bool); 5] = [
            (&[1, 2, 3, 4], &[1, 2, 3, 9], 0.75, true),
            (&[1, 2, 3, 4], &[1, 2, 9, 9], 0.75, false),
            (&[1, 2], &[1, 2, 7, 7, 7], 1.0, true),
            (&[], &[], 0.5, true),
            (&[], &[1], 0.5, false),
        ];
        for (a, b, t, want) in cases {
            assert_eq!(is_match(a, b, t), want, "{a:?} {b:?}");
        }
    }

    #[test]
    fn tokenizes_like_go() {
        // Go's TokensToString renderings, written as token numbers.
        let cases: [(&str, Vec<u8>); 3] = [
            ("2024-03-28", vec![D1 + 3, 3, D1 + 1, 3, D1 + 1]),
            (
                "Mar 16 ERROR abc",
                vec![MONTH, SPACE, D1 + 1, SPACE, ERROR, SPACE, C1 + 2],
            ),
            ("ip 10.0.0.1:80", vec![C1 + 1, SPACE, IPV4, 1, D1 + 1]),
        ];
        for (input, want) in cases {
            assert_eq!(tokenize(input.as_bytes()), want, "{input:?}");
        }
    }

    fn run(env: &[(&str, &str)], lines: &[&str]) -> Vec<(String, Vec<&'static str>)> {
        let t0 = Instant::now();
        let mut p = Pipeline::new(Arc::new(settings(env)));
        let mut out = Vec::new();
        for line in lines {
            out.extend(p.push(line.as_bytes().to_vec(), t0));
        }
        assert!(p.flush_due(t0 + Duration::from_millis(999)).is_empty());
        out.extend(p.flush_due(t0 + Duration::from_millis(1000)));
        out.into_iter()
            .map(|l| (String::from_utf8(l.content).unwrap(), l.tags))
            .collect()
    }

    #[test]
    fn combines_groups() {
        let lines = [
            "lone line",
            "2024-01-01 10:00:00 ERROR file-trace",
            "  at a.b(c)",
            "  at d.e(f)",
            "2024-01-01 10:00:01 INFO file-next",
            "{\"json\":1}",
            "  after json",
            "{",
            "  \"pretty\": true",
            "}",
            "panic: boom",
            "",
            "goroutine 1 [running]:",
            "main.main()",
            "\t/app/main.go:5",
            "2024-01-01 10:00:02 INFO last",
        ];
        let ml = vec!["multiline:auto_multiline"];
        assert_eq!(
            run(&[], &lines),
            [
                ("lone line".to_string(), vec![]),
                (
                    r"2024-01-01 10:00:00 ERROR file-trace\n  at a.b(c)\n  at d.e(f)".to_string(),
                    ml
                ),
                ("2024-01-01 10:00:01 INFO file-next".to_string(), vec![]),
                ("{\"json\":1}".to_string(), vec![]),
                ("after json".to_string(), vec![]),
                ("{\"pretty\":true}".to_string(), vec![]),
                (
                    "panic: boom\\n\\ngoroutine 1 [running]:\\nmain.main()\\n\t/app/main.go:5"
                        .to_string(),
                    vec!["multiline:go_stack"]
                ),
                ("2024-01-01 10:00:02 INFO last".to_string(), vec![]),
            ]
        );
        let off = run(
            &[("DD_LOGS_CONFIG_AUTO_MULTI_LINE_DETECTION", "false")],
            &lines[1..4],
        );
        let off: Vec<&str> = off.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(
            off,
            [
                "2024-01-01 10:00:00 ERROR file-trace",
                "at a.b(c)",
                "at d.e(f)"
            ]
        );
    }
}
