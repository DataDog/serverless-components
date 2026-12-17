// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Startup settings read once from the environment, and the agent's own log format.

use std::fmt;

use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// The level from `DD_LOG_LEVEL` (only that variable), `error` when unset. Go also takes
/// per-package rules and fails at startup on a spec it can't parse; here anything that is
/// not one bare level falls back to `error`.
pub fn log_level(raw: Option<&str>) -> LevelFilter {
    let Some(raw) = raw else {
        return LevelFilter::ERROR;
    };
    match raw.trim().to_lowercase().as_str() {
        "trace" => LevelFilter::TRACE,
        "debug" => LevelFilter::DEBUG,
        "info" => LevelFilter::INFO,
        "warn" | "warning" => LevelFilter::WARN,
        // No critical level in tracing: error is the closest.
        "error" | "critical" => LevelFilter::ERROR,
        "off" | "disabled" => LevelFilter::OFF,
        _ => LevelFilter::ERROR,
    }
}

/// The API key from `DD_API_KEY`, trimmed; `None` when unset, empty or only whitespace.
pub fn api_key(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
}

/// Go's serverless console format: `2006-01-02 15:04:05 UTC | SERVERLESS_INIT | DEBUG | msg`.
/// The field is the logger name, which depends on the mode (see `Mode::logger_name`).
pub struct GoFormat(pub &'static str);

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
        let date = time::OffsetDateTime::now_utc()
            .format(time::macros::format_description!(
                "[year]-[month]-[day] [hour]:[minute]:[second]"
            ))
            .map_err(|_| fmt::Error)?;
        write!(
            writer,
            "{date} UTC | {} | {} | ",
            self.0,
            level_name(event.metadata().level())
        )?;
        ctx.format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

fn level_name(level: &Level) -> &'static str {
    match *level {
        Level::TRACE => "TRACE",
        Level::DEBUG => "DEBUG",
        Level::INFO => "INFO",
        Level::WARN => "WARN",
        Level::ERROR => "ERROR",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_level_decision() {
        let cases = [
            (None, LevelFilter::ERROR),
            (Some("debug"), LevelFilter::DEBUG),
            (Some("DEBUG"), LevelFilter::DEBUG),
            (Some("trace"), LevelFilter::TRACE),
            (Some("info"), LevelFilter::INFO),
            (Some("warning"), LevelFilter::WARN),
            (Some("warn"), LevelFilter::WARN),
            (Some("critical"), LevelFilter::ERROR),
            (Some("disabled"), LevelFilter::OFF),
            (Some("off"), LevelFilter::OFF),
            (Some("verbose"), LevelFilter::ERROR),
        ];
        for (raw, want) in cases {
            assert_eq!(log_level(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn api_key_decision() {
        let cases = [
            (None, None),
            (Some(""), None),
            (Some("   "), None),
            (Some("\t\n"), None),
            (Some("abc"), Some("abc")),
            (Some(" abc\n"), Some("abc")),
        ];
        for (raw, want) in cases {
            assert_eq!(api_key(raw).as_deref(), want, "{raw:?}");
        }
    }
}
