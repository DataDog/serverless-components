// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Multi-line JSON aggregation for tailed files, ported from the Go Agent's `jsonAggregator` and
//! `IncrementalJSONValidator` (`pkg/logs/internal/decoder/preprocessor`). A line that starts a
//! JSON object or array but is not valid JSON on its own is buffered; following lines are fed to
//! a validator that walks the tokens like Go's `json.Decoder.Token`. Once the object closes, the
//! lines are concatenated and compacted into one log; if the JSON turns invalid, or the buffer
//! grows past the max message size, the buffered lines go on unchanged.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonState {
    Incomplete,
    Complete,
    Invalid,
}

/// Go's `json.Decoder` token states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenState {
    TopValue,
    ArrayStart,
    ArrayValue,
    ArrayComma,
    ObjectStart,
    ObjectKey,
    ObjectColon,
    ObjectValue,
    ObjectComma,
}

enum Step {
    Delim(u8),
    Value,
    /// No more complete tokens in the buffer (Go's `io.EOF` / `io.ErrUnexpectedEOF`).
    End,
    Error,
}

/// Go's `json.Decoder.Token`, over a buffer that grows with each write.
struct Tokens {
    buf: Vec<u8>,
    pos: usize,
    state: TokenState,
    stack: Vec<TokenState>,
    /// Go's decoder keeps `io.ErrUnexpectedEOF` once a value is cut off by the end of the
    /// buffer, so every later value read fails the same way.
    cut_off: bool,
}

impl Tokens {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            pos: 0,
            state: TokenState::TopValue,
            stack: Vec::new(),
            cut_off: false,
        }
    }

    fn value_allowed(&self) -> bool {
        matches!(
            self.state,
            TokenState::TopValue
                | TokenState::ArrayStart
                | TokenState::ArrayValue
                | TokenState::ObjectValue
        )
    }

    fn value_end(&mut self) {
        self.state = match self.state {
            TokenState::ArrayStart | TokenState::ArrayValue => TokenState::ArrayComma,
            TokenState::ObjectValue => TokenState::ObjectComma,
            s => s,
        };
    }

    fn open(&mut self, delim: u8, state: TokenState) -> Step {
        if !self.value_allowed() {
            return Step::Error;
        }
        self.pos += 1;
        self.stack.push(self.state);
        self.state = state;
        Step::Delim(delim)
    }

    fn close(&mut self, delim: u8, from: [TokenState; 2]) -> Step {
        if !from.contains(&self.state) {
            return Step::Error;
        }
        self.pos += 1;
        self.state = self.stack.pop().unwrap_or(TokenState::TopValue);
        self.value_end();
        Step::Delim(delim)
    }

    /// A scalar (string, number or literal) at `pos`, like Go's `Decoder.Decode`.
    fn scalar(&mut self) -> Result<(), Step> {
        if self.cut_off {
            return Err(Step::End);
        }
        match scan_scalar(&self.buf[self.pos..]) {
            Scan::Done(n) => {
                self.pos += n;
                Ok(())
            }
            Scan::CutOff => {
                self.cut_off = true;
                Err(Step::End)
            }
            Scan::Error => Err(Step::Error),
        }
    }

    fn next(&mut self) -> Step {
        use TokenState as S;
        loop {
            while self.buf.get(self.pos).is_some_and(|&c| is_space(c)) {
                self.pos += 1;
            }
            let Some(&c) = self.buf.get(self.pos) else {
                return Step::End;
            };
            match c {
                b'[' => return self.open(c, S::ArrayStart),
                b'{' => return self.open(c, S::ObjectStart),
                b']' => return self.close(c, [S::ArrayStart, S::ArrayComma]),
                b'}' => return self.close(c, [S::ObjectStart, S::ObjectComma]),
                b':' if self.state == S::ObjectColon => {
                    self.pos += 1;
                    self.state = S::ObjectValue;
                }
                b',' if self.state == S::ArrayComma => {
                    self.pos += 1;
                    self.state = S::ArrayValue;
                }
                b',' if self.state == S::ObjectComma => {
                    self.pos += 1;
                    self.state = S::ObjectKey;
                }
                b':' | b',' => return Step::Error,
                b'"' if matches!(self.state, S::ObjectStart | S::ObjectKey) => {
                    return match self.scalar() {
                        Ok(()) => {
                            self.state = S::ObjectColon;
                            Step::Value
                        }
                        Err(step) => step,
                    };
                }
                _ => {
                    if !self.value_allowed() {
                        return Step::Error;
                    }
                    return match self.scalar() {
                        Ok(()) => {
                            self.value_end();
                            Step::Value
                        }
                        Err(step) => step,
                    };
                }
            }
        }
    }
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n')
}

enum Scan {
    Done(usize),
    CutOff,
    Error,
}

/// Scans one JSON string, number or literal from the start of `b` with Go's scanner rules. A
/// value ends at the first byte that can't continue it; the end of `b` ends a number or literal
/// that is complete there.
fn scan_scalar(b: &[u8]) -> Scan {
    match b.first() {
        Some(b'"') => scan_string(b),
        Some(b'-' | b'0'..=b'9') => scan_number(b),
        Some(b't') => scan_literal(b, b"true"),
        Some(b'f') => scan_literal(b, b"false"),
        Some(b'n') => scan_literal(b, b"null"),
        _ => Scan::Error,
    }
}

fn scan_string(b: &[u8]) -> Scan {
    let mut i = 1;
    while let Some(&c) = b.get(i) {
        match c {
            b'"' => return Scan::Done(i + 1),
            b'\\' => {
                let Some(&e) = b.get(i + 1) else {
                    return Scan::CutOff;
                };
                match e {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i += 2,
                    b'u' => {
                        for k in 0..4 {
                            match b.get(i + 2 + k) {
                                None => return Scan::CutOff,
                                Some(h) if h.is_ascii_hexdigit() => {}
                                Some(_) => return Scan::Error,
                            }
                        }
                        i += 6;
                    }
                    _ => return Scan::Error,
                }
            }
            c if c < 0x20 => return Scan::Error,
            _ => i += 1,
        }
    }
    Scan::CutOff
}

fn scan_number(b: &[u8]) -> Scan {
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut i = usize::from(b[0] == b'-');
    match b.get(i) {
        None => return Scan::CutOff,
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => i += digits(i),
        Some(_) => return Scan::Error,
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        match digits(i) {
            0 if i == b.len() => return Scan::CutOff,
            0 => return Scan::Error,
            n => i += n,
        }
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        match digits(i) {
            0 if i == b.len() => return Scan::CutOff,
            0 => return Scan::Error,
            n => i += n,
        }
    }
    Scan::Done(i)
}

fn scan_literal(b: &[u8], word: &[u8]) -> Scan {
    for (i, &w) in word.iter().enumerate() {
        match b.get(i) {
            None => return Scan::CutOff,
            Some(&c) if c == w => {}
            Some(_) => return Scan::Error,
        }
    }
    Scan::Done(word.len())
}

/// Go's `IncrementalJSONValidator`.
struct Validator {
    tokens: Tokens,
    objects: i64,
}

impl Validator {
    fn new() -> Self {
        Self {
            tokens: Tokens::new(),
            objects: 0,
        }
    }

    /// Feeds a line. It is invalid when the line yields no token, or its last token is an array
    /// bracket outside any object.
    fn write(&mut self, line: &[u8]) -> JsonState {
        self.tokens.buf.extend_from_slice(line);
        let mut valid = false;
        loop {
            match self.tokens.next() {
                Step::End => break,
                Step::Error => return JsonState::Invalid,
                Step::Value => valid = true,
                Step::Delim(d) => {
                    valid = true;
                    match d {
                        b'{' => self.objects += 1,
                        b'}' => self.objects -= 1,
                        _ if self.objects == 0 => valid = false,
                        _ => {}
                    }
                }
            }
        }
        if !valid {
            JsonState::Invalid
        } else if self.objects <= 0 {
            JsonState::Complete
        } else {
            JsonState::Incomplete
        }
    }
}

/// Go's `json.Valid`: exactly one JSON value, with only whitespace around it.
fn valid(b: &[u8]) -> bool {
    let mut tokens = Tokens::new();
    tokens.buf.extend_from_slice(b);
    let mut values = 0;
    loop {
        match tokens.next() {
            Step::End => break,
            Step::Error => return false,
            Step::Delim(_) | Step::Value => {
                if tokens.stack.is_empty() && tokens.state == TokenState::TopValue {
                    values += 1;
                }
            }
        }
    }
    !tokens.cut_off && tokens.stack.is_empty() && values == 1
}

/// Go's `json.Compact`: the value without the whitespace outside strings, or `None` when `b` is
/// not one valid JSON value.
fn compact(b: &[u8]) -> Option<Vec<u8>> {
    if !valid(b) {
        return None;
    }
    let mut out = Vec::with_capacity(b.len());
    let (mut in_string, mut escaped) = (false, false);
    for &c in b {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
        } else if !is_space(c) {
            in_string = c == b'"';
            out.push(c);
        }
    }
    Some(out)
}

/// Whether the first non-whitespace byte opens an object or an array.
fn starts_with_container(b: &[u8]) -> bool {
    b.iter()
        .find(|&&c| !is_space(c))
        .is_some_and(|&c| c == b'{' || c == b'[')
}

/// What [`JsonAggregator::process`] returns: lines passed on unchanged, or one compacted log.
pub enum JsonOutput {
    Lines(Vec<Vec<u8>>),
    Aggregated(Vec<u8>),
}

/// Go's `jsonAggregator`.
pub struct JsonAggregator {
    validator: Validator,
    lines: Vec<Vec<u8>>,
    size: usize,
    max_size: usize,
}

impl JsonAggregator {
    pub fn new(max_size: usize) -> Self {
        Self {
            validator: Validator::new(),
            lines: Vec::new(),
            size: 0,
            max_size,
        }
    }

    pub fn process(&mut self, line: Vec<u8>) -> JsonOutput {
        if self.lines.is_empty() && (!starts_with_container(&line) || valid(&line)) {
            return JsonOutput::Lines(vec![line]);
        }
        // The line's raw size counts its newline.
        self.size += line.len() + 1;
        let state = self.validator.write(&line);
        self.lines.push(line);
        if self.size > self.max_size {
            return JsonOutput::Lines(self.flush());
        }
        match state {
            JsonState::Incomplete => JsonOutput::Lines(Vec::new()),
            JsonState::Invalid => JsonOutput::Lines(self.flush()),
            JsonState::Complete if self.lines.len() == 1 => JsonOutput::Lines(self.flush()),
            JsonState::Complete => match compact(&self.lines.concat()) {
                Some(joined) => {
                    self.flush();
                    JsonOutput::Aggregated(joined)
                }
                None => JsonOutput::Lines(self.flush()),
            },
        }
    }

    /// The buffered lines, unchanged.
    pub fn flush(&mut self) -> Vec<Vec<u8>> {
        self.validator = Validator::new();
        self.size = 0;
        std::mem::take(&mut self.lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_like_go() {
        let cases: [(&[&str], JsonState); 9] = [
            (&["{"], JsonState::Incomplete),
            (
                &["{", "  \"a\": 1,", "  \"b\": [1, 2]", "}"],
                JsonState::Complete,
            ),
            (&["{", "  \"a\": {", "  }"], JsonState::Incomplete),
            (&["{", ""], JsonState::Invalid),
            (&["["], JsonState::Invalid),
            (&["[{"], JsonState::Incomplete),
            (&["{", "  \"a\" 1"], JsonState::Invalid),
            // A value cut off by the end of a line fails every later line.
            (&["{", "  \"a\": \"b", "c\"}"], JsonState::Invalid),
            (&["{", "  \"a\": tru", "e}"], JsonState::Invalid),
        ];
        for (lines, want) in cases {
            let mut v = Validator::new();
            let got = lines.iter().map(|l| v.write(l.as_bytes())).last();
            assert_eq!(got, Some(want), "{lines:?}");
        }
    }

    #[test]
    fn valid_and_compact() {
        let cases = [
            (r#"{"a":1}"#, Some(r#"{"a":1}"#)),
            (r#" { "a" : [ 1 , "x y" ] } "#, Some(r#"{"a":[1,"x y"]}"#)),
            (r#"{"a":"\"}"}"#, Some(r#"{"a":"\"}"}"#)),
            ("1", Some("1")),
            ("{}{}", None),
            ("{", None),
            ("", None),
            (r#"{"a":01}"#, None),
            (r#"{"a":"\x"}"#, None),
        ];
        for (input, want) in cases {
            let got = compact(input.as_bytes()).map(|v| String::from_utf8(v).unwrap());
            assert_eq!(got.as_deref(), want, "{input:?}");
        }
    }

    #[test]
    fn aggregates() {
        let run = |lines: &[&str], max_size: usize| {
            let mut a = JsonAggregator::new(max_size);
            let mut out = Vec::new();
            for l in lines {
                match a.process(l.as_bytes().to_vec()) {
                    JsonOutput::Lines(ls) => out.extend(ls),
                    JsonOutput::Aggregated(j) => out.push([b"J:".to_vec(), j].concat()),
                }
            }
            out.extend(a.flush());
            out.into_iter()
                .map(|l| String::from_utf8(l).unwrap())
                .collect::<Vec<_>>()
        };
        let pretty = ["{", "  \"a\": 1,", "  \"b\": \"x\"", "}"];
        assert_eq!(run(&pretty, 1000), [r#"J:{"a":1,"b":"x"}"#]);
        assert_eq!(run(&["plain", r#"{"a":1}"#], 1000), ["plain", r#"{"a":1}"#]);
        assert_eq!(run(&["{", "oops", "after"], 1000), ["{", "oops", "after"]);
        assert_eq!(run(&["{", "  \"a\": 1"], 1000), ["{", "  \"a\": 1"]);
        assert_eq!(
            run(&pretty, 12),
            ["{", "  \"a\": 1,", "  \"b\": \"x\"", "}"]
        );
    }
}
