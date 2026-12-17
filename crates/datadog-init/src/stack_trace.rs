// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Go stack trace aggregation for tailed files, ported from the Go Agent's
//! `stackTraceAggregator` and `GoStackTraceParser` (`pkg/logs/internal/decoder/preprocessor`).
//! A Go crash header (`panic:`, `fatal error:`, ...) starts buffering; lines the parser accepts
//! join it. When a line doesn't fit, the trace is joined with a literal `\n` if it had at least
//! one goroutine or register block, else its lines go on one by one. Trailing lines the parser
//! hasn't confirmed (a function line without its file line) go on alone after it.

use crate::multiline::ESCAPED_LINE_FEED;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    InHeader,
    BetweenChunks,
    InChunk,
    InRegDump,
}

/// Go's `GoStackTraceParser`.
struct GoParser {
    state: State,
    chunks: usize,
    expect_file: bool,
    uncommitted: usize,
}

impl GoParser {
    fn new() -> Self {
        Self {
            state: State::InHeader,
            chunks: 0,
            expect_file: false,
            uncommitted: 0,
        }
    }

    fn is_start(line: &[u8]) -> bool {
        line.starts_with(b"panic:")
            || line.starts_with(b"fatal error:")
            || line.starts_with(b"runtime:")
            || line.starts_with(b"unexpected fault address")
            || (line.starts_with(b"SIG") && line.windows(2).any(|w| w == b": "))
    }

    fn accept(&mut self, line: &[u8]) -> bool {
        let Some(&first) = line.first() else {
            match self.state {
                State::InHeader | State::InRegDump => self.uncommitted = 0,
                State::InChunk if self.expect_file => self.uncommitted += 1,
                State::InChunk => self.uncommitted = 0,
                State::BetweenChunks => {}
            }
            self.state = State::BetweenChunks;
            return true;
        };
        if self.state != State::InHeader && Self::is_start(line) {
            return false;
        }
        match self.state {
            State::InHeader => {
                let ok = first == b'\t'
                    || [
                        &b"[signal "[..],
                        b"fatal error:",
                        b"PC=",
                        b"signal ",
                        b"runtime:",
                    ]
                    .iter()
                    .any(|p| line.starts_with(p));
                if ok {
                    self.uncommitted = 0;
                }
                ok
            }
            State::BetweenChunks => {
                let next = if line.starts_with(b"goroutine ") || line.starts_with(b"runtime stack:")
                {
                    State::InChunk
                } else if is_register_dump_start(line) {
                    State::InRegDump
                } else {
                    return false;
                };
                self.expect_file = false;
                self.chunks += 1;
                self.uncommitted = 0;
                self.state = next;
                true
            }
            State::InChunk => {
                if self.expect_file {
                    if first != b'\t' {
                        return false;
                    }
                    self.expect_file = false;
                    self.uncommitted = 0;
                    true
                } else if first.is_ascii_alphabetic() {
                    self.expect_file = true;
                    self.uncommitted = 1;
                    true
                } else if line.starts_with(b"...") {
                    self.uncommitted = 0;
                    true
                } else {
                    false
                }
            }
            State::InRegDump => {
                let ok = valid_register_line(line);
                if ok {
                    self.uncommitted = 0;
                }
                ok
            }
        }
    }
}

/// The first line of a register dump: a valid register line led by `r0`, `rax`, `eax`, `trap`
/// or `ra`.
fn is_register_dump_start(line: &[u8]) -> bool {
    if !valid_register_line(line) {
        return false;
    }
    let name_len = line
        .iter()
        .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .count();
    matches!(&line[..name_len], b"r0" | b"rax" | b"eax" | b"trap" | b"ra")
}

/// `<name> 0x<hex>`, optionally followed by a tab and a second pair.
fn valid_register_line(line: &[u8]) -> bool {
    let Some(rest) = register_pair(line) else {
        return false;
    };
    match rest.split_first() {
        None => true,
        Some((b'\t', second)) => register_pair(second).is_some_and(<[u8]>::is_empty),
        Some(_) => false,
    }
}

/// Consumes `name ws 0x hex`: a name of 2 to 8 bytes (`[a-z][a-z0-9]*`), spaces or tabs, then
/// `0x` and hex digits. Returns the rest.
fn register_pair(b: &[u8]) -> Option<&[u8]> {
    if !b.first()?.is_ascii_lowercase() {
        return None;
    }
    let name = 1 + b[1..]
        .iter()
        .take(7)
        .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .count();
    if name < 2 {
        return None;
    }
    let ws = b[name..]
        .iter()
        .take_while(|&&c| c == b' ' || c == b'\t')
        .count();
    let rest = b[name + ws..].strip_prefix(b"0x").filter(|_| ws > 0)?;
    let hex = rest.iter().take_while(|c| c.is_ascii_hexdigit()).count();
    (hex > 0).then(|| &rest[hex..])
}

/// One output of the aggregator: a line passed on, or a combined trace.
#[derive(Debug, PartialEq, Eq)]
pub enum Trace<T> {
    Line(T),
    Combined(Vec<u8>),
}

/// Go's `stackTraceAggregator` with the `go` parser.
pub struct StackTraceAggregator<T> {
    parser: GoParser,
    lines: Vec<T>,
    /// Length of the lines joined with `\n` so far.
    joined_len: usize,
    max_size: usize,
}

impl<T: AsRef<[u8]>> StackTraceAggregator<T> {
    pub fn new(max_size: usize) -> Self {
        Self {
            parser: GoParser::new(),
            lines: Vec::new(),
            joined_len: 0,
            max_size,
        }
    }

    pub fn process(&mut self, line: T) -> Vec<Trace<T>> {
        let mut out = Vec::new();
        let len = line.as_ref().len();
        if !self.lines.is_empty() {
            if self.parser.accept(line.as_ref()) {
                if self.joined_len + ESCAPED_LINE_FEED.len() + len >= self.max_size {
                    out.extend(self.take().into_iter().map(Trace::Line));
                    out.push(Trace::Line(line));
                } else {
                    self.joined_len += ESCAPED_LINE_FEED.len() + len;
                    self.lines.push(line);
                }
                return out;
            }
            self.resolve(&mut out);
        }
        if GoParser::is_start(line.as_ref()) {
            self.joined_len = len;
            self.lines.push(line);
            self.parser = GoParser::new();
        } else {
            out.push(Trace::Line(line));
        }
        out
    }

    pub fn flush(&mut self) -> Vec<Trace<T>> {
        let mut out = Vec::new();
        self.resolve(&mut out);
        out
    }

    fn take(&mut self) -> Vec<T> {
        self.joined_len = 0;
        std::mem::take(&mut self.lines)
    }

    fn resolve(&mut self, out: &mut Vec<Trace<T>>) {
        if self.lines.is_empty() {
            return;
        }
        let rollback = self.parser.uncommitted;
        let mut lines = self.take();
        let tail = if rollback > 0 && rollback < lines.len() {
            lines.split_off(lines.len() - rollback)
        } else {
            Vec::new()
        };
        if self.parser.chunks > 0 && lines.len() > 1 {
            let parts: Vec<&[u8]> = lines.iter().map(AsRef::as_ref).collect();
            out.push(Trace::Combined(parts.join(ESCAPED_LINE_FEED)));
        } else {
            out.extend(lines.into_iter().map(Trace::Line));
        }
        out.extend(tail.into_iter().map(Trace::Line));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_lines() {
        let cases = [
            ("rax    0x0", true),
            ("r0      0x1\tr1      0xff", true),
            ("oldmask 0x0", true),
            ("rax 0x", false),
            ("rax0x1", false),
            ("level=info ts=1", false),
            ("r0 0x1\tr1", false),
            ("abcdefghi 0x1", false),
        ];
        for (line, want) in cases {
            assert_eq!(valid_register_line(line.as_bytes()), want, "{line:?}");
        }
        assert!(is_register_dump_start(b"trap    0x6"));
        assert!(!is_register_dump_start(b"rbx    0x6"));
    }

    #[test]
    fn aggregates_go_traces() {
        let run = |lines: &[&str], max_size: usize| {
            let mut a = StackTraceAggregator::<Vec<u8>>::new(max_size);
            let mut out = Vec::new();
            for l in lines {
                out.extend(a.process(l.as_bytes().to_vec()));
            }
            out.extend(a.flush());
            out.into_iter()
                .map(|t| match t {
                    Trace::Line(l) => String::from_utf8(l).unwrap(),
                    Trace::Combined(c) => format!("C:{}", String::from_utf8(c).unwrap()),
                })
                .collect::<Vec<_>>()
        };
        let panic = [
            "panic: boom",
            "",
            "goroutine 1 [running]:",
            "main.main()",
            "\t/app/main.go:5 +0x1d",
        ];
        let combined =
            r"C:panic: boom\n\ngoroutine 1 [running]:\nmain.main()\n	/app/main.go:5 +0x1d";
        assert_eq!(run(&panic, 1000), [combined]);
        // An unconfirmed function line goes on alone after the trace.
        let mut with_tail = panic.to_vec();
        with_tail.extend(["exit status 2", "2024-01-01 next"]);
        assert_eq!(
            run(&with_tail, 1000),
            [combined, "exit status 2", "2024-01-01 next"]
        );
        // No goroutine block: lines go on one by one.
        assert_eq!(
            run(&["panic: boom", "\tdetail", "other"], 1000),
            ["panic: boom", "\tdetail", "other"]
        );
        // A new header ends the trace and starts another.
        assert_eq!(
            run(&["panic: a", "goroutine 1 [x]:", "panic: b"], 1000),
            ["panic: a", "goroutine 1 [x]:", "panic: b"]
        );
        assert_eq!(
            run(&["panic: a", "", "goroutine 1 [x]:", "f()", "\tg"], 1000),
            [r"C:panic: a\n\ngoroutine 1 [x]:\nf()\n	g"]
        );
        // Too big: the buffered lines and the current one go on alone.
        assert_eq!(
            run(&["panic: boom", "", "goroutine 1 [running]:"], 20),
            ["panic: boom", "", "goroutine 1 [running]:"]
        );
    }
}
