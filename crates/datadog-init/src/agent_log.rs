// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! datadog-init's own logs, like Go serverless-init's: plain text on stdout as
//! `2006-01-02 15:04:05 UTC | SERVERLESS_INIT | LEVEL | message`, level `error` unless
//! `DD_LOG_LEVEL` says otherwise. They never reach the logs pipeline, which only reads the
//! app's pipes and tailed files.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// Installs the global subscriber. Returns false when `DD_LOG_LEVEL` is invalid: Go's logger
/// setup then fails and serverless-init exits before doing anything.
pub fn init(dd_log_level: Option<&str>, logger_name: &'static str) -> bool {
    let Some(level) = level_filter(dd_log_level) else {
        return false;
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .event_format(GoFormat(logger_name))
        .with_writer(std::io::stdout)
        .init();
    true
}

/// Go's `ForOneShot(name, "error", true)` and `ParseLevelRules`: `DD_LOG_LEVEL` if set (even
/// empty), else `error`. The spec is comma-separated; at most one bare level (case-insensitive,
/// `warning` and `disabled` accepted), `pkg=level` rules select Go packages so they never apply
/// here, and with no bare level the default is `info`. `None` when Go rejects the spec.
/// `critical` hides everything: datadog-init has no critical logs.
fn level_filter(dd_log_level: Option<&str>) -> Option<LevelFilter> {
    let Some(spec) = dd_log_level else {
        return Some(LevelFilter::ERROR);
    };
    if spec.trim().is_empty() {
        return None;
    }
    let mut default = None;
    let mut any = false;
    for instruction in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        any = true;
        match instruction.split_once('=') {
            Some((pattern, level)) => {
                if pattern.trim().is_empty() {
                    return None;
                }
                parse_level(level.trim())?;
            }
            None => {
                if default.is_some() {
                    return None;
                }
                default = Some(parse_level(instruction)?);
            }
        }
    }
    if !any {
        return None;
    }
    Some(default.unwrap_or(LevelFilter::INFO))
}

fn parse_level(level: &str) -> Option<LevelFilter> {
    match level.to_lowercase().as_str() {
        "trace" => Some(LevelFilter::TRACE),
        "debug" => Some(LevelFilter::DEBUG),
        "info" => Some(LevelFilter::INFO),
        "warn" | "warning" => Some(LevelFilter::WARN),
        "error" => Some(LevelFilter::ERROR),
        "critical" | "off" | "disabled" => Some(LevelFilter::OFF),
        _ => None,
    }
}

struct GoFormat(&'static str);

impl<S, N> FormatEvent<S, N> for GoFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let level = match *event.metadata().level() {
            Level::TRACE => "TRACE",
            Level::DEBUG => "DEBUG",
            Level::INFO => "INFO",
            Level::WARN => "WARN",
            Level::ERROR => "ERROR",
        };
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        write!(writer, "{} | {} | {level} | ", utc_date(secs), self.0)?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// Go's log date layout `2006-01-02 15:04:05 MST`, in UTC.
fn utc_date(unix_secs: u64) -> String {
    let days = i64::try_from(unix_secs / 86_400).unwrap_or_default();
    let rem = unix_secs % 86_400;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_from_dd_log_level() {
        let cases: [(Option<&str>, Option<LevelFilter>); 16] = [
            (None, Some(LevelFilter::ERROR)),
            (Some("debug"), Some(LevelFilter::DEBUG)),
            (Some("DEBUG"), Some(LevelFilter::DEBUG)),
            (Some("trace"), Some(LevelFilter::TRACE)),
            (Some("info"), Some(LevelFilter::INFO)),
            (Some("warn"), Some(LevelFilter::WARN)),
            (Some("Warning"), Some(LevelFilter::WARN)),
            (Some("error"), Some(LevelFilter::ERROR)),
            (Some("critical"), Some(LevelFilter::OFF)),
            (Some("off"), Some(LevelFilter::OFF)),
            (Some("disabled"), Some(LevelFilter::OFF)),
            (Some(" debug , pkg/logs=trace"), Some(LevelFilter::DEBUG)),
            (Some("pkg/logs=trace"), Some(LevelFilter::INFO)),
            (Some(""), None),
            (Some("verbose"), None),
            (Some("info,debug"), None),
        ];
        for (env, want) in cases {
            assert_eq!(level_filter(env), want, "DD_LOG_LEVEL={env:?}");
        }
    }

    #[test]
    fn date_in_go_layout() {
        assert_eq!(utc_date(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_date(1_709_210_096), "2024-02-29 12:34:56 UTC");
        assert_eq!(utc_date(1_798_761_599), "2026-12-31 23:59:59 UTC");
    }
}
