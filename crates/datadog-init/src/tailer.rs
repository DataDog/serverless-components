// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! File tailing for `DD_SERVERLESS_LOG_PATH`, like the Go Agent's file launcher with
//! `tailing_mode: end`: files matching the path or glob at startup are read from their end,
//! files found by a later scan from their start. Lines go through auto multiline detection.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::debug;

use crate::logs::{Origin, Shaper, split_lines};
use crate::multiline::Combiner;

/// Go's default `logs_config.file_scan_period`.
const DEFAULT_SCAN_PERIOD: Duration = Duration::from_secs(10);
const READ_INTERVAL: Duration = Duration::from_millis(100);

/// `DD_LOGS_CONFIG_FILE_SCAN_PERIOD` in seconds (fractions allowed), else 10 s.
pub fn scan_period(get: &impl Fn(&str) -> Option<String>) -> Duration {
    get("DD_LOGS_CONFIG_FILE_SCAN_PERIOD")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .map_or(DEFAULT_SCAN_PERIOD, Duration::from_secs_f64)
}

struct Tailed {
    offset: u64,
    pending: Vec<u8>,
    combiner: Combiner,
}

/// Scans once now (so files that exist before the app starts are tailed from their end), then
/// tails in the background.
pub fn start(pattern: &str, scan_period: Duration, shaper: Arc<Shaper>) {
    let mut files: HashMap<PathBuf, Tailed> = HashMap::new();
    for path in matching(pattern) {
        let offset = std::fs::metadata(&path)
            .map(|m| m.len())
            .unwrap_or_default();
        debug!("datadog-init: tailing {} from its end", path.display());
        files.insert(path, new_tailed(offset));
    }
    let pattern = pattern.to_string();
    tokio::spawn(async move {
        let mut last_scan = Instant::now();
        let mut tick = tokio::time::interval(READ_INTERVAL);
        loop {
            tick.tick().await;
            let now = Instant::now();
            if now.duration_since(last_scan) >= scan_period {
                last_scan = now;
                for path in matching(&pattern) {
                    files.entry(path).or_insert_with_key(|p| {
                        debug!("datadog-init: tailing {} from its start", p.display());
                        new_tailed(0)
                    });
                }
            }
            for (path, tailed) in &mut files {
                read_new(path, tailed, &shaper, now);
            }
        }
    });
}

fn new_tailed(offset: u64) -> Tailed {
    Tailed {
        offset,
        pending: Vec::new(),
        combiner: Combiner::default(),
    }
}

/// Regular files matching the glob, like Go's `filepath.Glob`.
fn matching(pattern: &str) -> Vec<PathBuf> {
    match glob::glob(pattern) {
        Ok(paths) => paths.flatten().filter(|p| p.is_file()).collect(),
        Err(e) => {
            debug!("datadog-init: bad log path {pattern}: {e}");
            Vec::new()
        }
    }
}

fn read_new(path: &Path, tailed: &mut Tailed, shaper: &Shaper, now: Instant) {
    let mut buf = Vec::new();
    if let Ok(mut file) = std::fs::File::open(path) {
        let len = file.metadata().map(|m| m.len()).unwrap_or_default();
        if len < tailed.offset {
            // Truncated: start over.
            tailed.offset = 0;
            tailed.pending.clear();
        }
        if len > tailed.offset
            && file.seek(SeekFrom::Start(tailed.offset)).is_ok()
            && let Ok(n) = file.take(len - tailed.offset).read_to_end(&mut buf)
        {
            tailed.offset += n as u64;
        }
    }
    for line in split_lines(&mut tailed.pending, &buf) {
        for log in tailed.combiner.push(line, now) {
            shaper.handle(&log, Origin::File(path));
        }
    }
    if let Some(log) = tailed.combiner.flush_due(now) {
        shaper.handle(&log, Origin::File(path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_period_from_env() {
        let cases = [
            (None, DEFAULT_SCAN_PERIOD),
            (Some("1"), Duration::from_secs(1)),
            (Some("0.5"), Duration::from_millis(500)),
            (Some("0"), DEFAULT_SCAN_PERIOD),
            (Some("soon"), DEFAULT_SCAN_PERIOD),
        ];
        for (v, want) in cases {
            let get = |_: &str| v.map(str::to_string);
            assert_eq!(scan_period(&get), want, "{v:?}");
        }
    }
}
