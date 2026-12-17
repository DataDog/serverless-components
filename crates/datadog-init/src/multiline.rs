// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Auto multiline detection for tailed files, ported from the Go Agent's
//! `pkg/logs/internal/decoder/preprocessor` with its defaults: a line whose first 60 bytes look
//! like a timestamp (tokenizer + token graph, threshold 0.5) starts a group; a JSON object line
//! stands alone; other lines join the open group with a literal `\n` (backslash, n). Groups
//! flush on the next start or alone line, or 1 s after the last line. Each output is trimmed.
//! Not ported: multi-line JSON aggregation, Go stack trace aggregation, user samples.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::bytes::Regex;

/// Go's `logs_config.aggregation_timeout`.
pub const FLUSH_TIMEOUT: Duration = Duration::from_millis(1000);
/// Go's `logs_config.auto_multi_line.tokenizer_max_input_bytes`.
const TOKENIZER_MAX_BYTES: usize = 60;
const MATCH_THRESHOLD: f64 = 0.5;
const MINIMUM_TOKEN_LENGTH: usize = 8;
const ESCAPED_LINE_FEED: &[u8] = b"\\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Label {
    StartGroup,
    NoAggregate,
    Aggregate,
}

/// Combines lines into logs. Feed lines with [`Combiner::push`]; call [`Combiner::flush_due`]
/// regularly.
#[derive(Default)]
pub struct Combiner {
    bucket: Vec<Vec<u8>>,
    last_push: Option<Instant>,
}

impl Combiner {
    /// Adds a line (without its `\n`) and returns the logs it completes.
    pub fn push(&mut self, line: Vec<u8>, now: Instant) -> Vec<Vec<u8>> {
        self.last_push = Some(now);
        let label = if line.is_empty() {
            Label::Aggregate
        } else {
            label(&line)
        };
        let mut out = Vec::new();
        match label {
            Label::NoAggregate => {
                out.extend(self.flush());
                out.push(trim(&line));
            }
            Label::Aggregate if self.bucket.is_empty() => out.push(trim(&line)),
            Label::StartGroup => {
                out.extend(self.flush());
                self.bucket.push(line);
            }
            Label::Aggregate => self.bucket.push(line),
        }
        out
    }

    /// The open group, once nothing was added for [`FLUSH_TIMEOUT`].
    pub fn flush_due(&mut self, now: Instant) -> Option<Vec<u8>> {
        let due = self
            .last_push
            .is_some_and(|t| now.duration_since(t) >= FLUSH_TIMEOUT);
        if due { self.flush() } else { None }
    }

    fn flush(&mut self) -> Option<Vec<u8>> {
        if self.bucket.is_empty() {
            return None;
        }
        let joined = std::mem::take(&mut self.bucket).join(ESCAPED_LINE_FEED);
        Some(trim(&joined))
    }
}

fn trim(b: &[u8]) -> Vec<u8> {
    b.trim_ascii().to_vec()
}

/// The labeler with the JSON and timestamp detectors (no user samples configured).
fn label(line: &[u8]) -> Label {
    static JSON: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r#"^\s*\{\s*["}]"#).ok());
    if JSON.as_ref().is_some_and(|re| re.is_match(line)) {
        return Label::NoAggregate;
    }
    let tokens = tokenize(&line[..line.len().min(TOKENIZER_MAX_BYTES)]);
    if TOKEN_GRAPH.match_probability(&tokens) > MATCH_THRESHOLD {
        Label::StartGroup
    } else {
        Label::Aggregate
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

    #[test]
    fn labels_lines() {
        let cases = [
            ("2024-01-01 10:00:00 ERROR file-trace", Label::StartGroup),
            ("2024-03-28T13:45:30.123456Z starting", Label::StartGroup),
            ("Jan 21 18:20:11 +0000 2024 hello", Label::StartGroup),
            ("28/Mar/2024:13:45:30 GET /", Label::StartGroup),
            ("  at a.b(c)", Label::Aggregate),
            ("file-appended secret-42", Label::Aggregate),
            ("12:30:2017", Label::Aggregate),
            ("{\"level\":\"info\"}", Label::NoAggregate),
            ("  {}", Label::NoAggregate),
        ];
        for (line, want) in cases {
            assert_eq!(label(line.as_bytes()), want, "{line:?}");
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

    #[test]
    fn combines_groups() {
        let t0 = Instant::now();
        let mut c = Combiner::default();
        let mut out = Vec::new();
        for line in [
            "lone line",
            "2024-01-01 10:00:00 ERROR file-trace",
            "  at a.b(c)",
            "  at d.e(f)",
            "2024-01-01 10:00:01 INFO file-next",
            "{\"json\":1}",
            "  after json",
        ] {
            out.extend(c.push(line.as_bytes().to_vec(), t0));
        }
        let pushed_next = c.push(b"2024-01-01 10:00:02 INFO last".to_vec(), t0);
        assert!(pushed_next.is_empty());
        assert_eq!(c.flush_due(t0 + Duration::from_millis(999)), None);
        out.extend(c.flush_due(t0 + FLUSH_TIMEOUT));
        let out: Vec<String> = out
            .into_iter()
            .map(|l| String::from_utf8(l).unwrap())
            .collect();
        assert_eq!(
            out,
            [
                "lone line",
                r"2024-01-01 10:00:00 ERROR file-trace\n  at a.b(c)\n  at d.e(f)",
                "2024-01-01 10:00:01 INFO file-next",
                "{\"json\":1}",
                "after json",
                "2024-01-01 10:00:02 INFO last",
            ]
        );
    }
}
