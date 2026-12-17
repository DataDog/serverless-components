// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! File tailing for `DD_SERVERLESS_LOG_PATH`, like the Go Agent's file launcher with
//! `tailing_mode: end`: files matching the path or glob at startup are read from their end,
//! files found by a later scan from their start. At most `DD_LOGS_CONFIG_OPEN_FILES_LIMIT`
//! files are tailed, picked by name or by modification time. Each scan stops tailing files that
//! no longer match or were pushed out by the limit, and checks tailed files for rotation (a new
//! file at the path, or a shorter one): the old file is still read for the close timeout, the new
//! one from its start. Lines go through auto multiline detection.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tracing::debug;

use crate::logs::{Origin, Shaper, split_lines};
use crate::multiline::{Log, Pipeline, Settings};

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

/// The file launcher's settings.
pub struct Config {
    pub scan_period: Duration,
    /// `DD_LOGS_CONFIG_OPEN_FILES_LIMIT`, 500 by default; a bad value is 0 (no file).
    pub open_files_limit: usize,
    /// `DD_LOGS_CONFIG_FILE_WILDCARD_SELECTION_MODE=by_modification_time`; anything else is
    /// `by_name`.
    pub by_mod_time: bool,
    /// `DD_LOGS_CONFIG_CLOSE_TIMEOUT` in seconds, 60 by default: how long a rotated file is still
    /// read.
    pub close_timeout: Duration,
    pub multiline: Arc<Settings>,
}

impl Config {
    pub fn from_env(get: &impl Fn(&str) -> Option<String>) -> Self {
        let int = |key: &str, default: i64| match get(key).filter(|v| !v.is_empty()) {
            Some(v) => v.parse::<i64>().unwrap_or_default(),
            None => default,
        };
        let mode = get("DD_LOGS_CONFIG_FILE_WILDCARD_SELECTION_MODE");
        if mode
            .as_deref()
            .is_some_and(|m| m != "by_name" && m != "by_modification_time")
        {
            debug!("datadog-init: unknown wildcard mode {mode:?}, using by_name");
        }
        Self {
            scan_period: scan_period(get),
            open_files_limit: usize::try_from(int("DD_LOGS_CONFIG_OPEN_FILES_LIMIT", 500))
                .unwrap_or_default(),
            by_mod_time: mode.as_deref() == Some("by_modification_time"),
            close_timeout: Duration::from_secs(
                u64::try_from(int("DD_LOGS_CONFIG_CLOSE_TIMEOUT", 60)).unwrap_or_default(),
            ),
            multiline: Arc::new(Settings::from_env(get)),
        }
    }
}

struct Tailed {
    file: File,
    offset: u64,
    pending: Vec<u8>,
    pipeline: Pipeline,
}

impl Tailed {
    fn open(path: &Path, from_end: bool, settings: &Arc<Settings>) -> Option<Self> {
        let mut file = File::open(path)
            .inspect_err(|e| debug!("datadog-init: can't tail {}: {e}", path.display()))
            .ok()?;
        let offset = if from_end {
            file.seek(SeekFrom::End(0)).ok()?
        } else {
            0
        };
        debug!(
            "datadog-init: tailing {} from its {}",
            path.display(),
            if from_end { "end" } else { "start" }
        );
        Some(Self {
            file,
            offset,
            pending: Vec::new(),
            pipeline: Pipeline::new(Arc::clone(settings)),
        })
    }

    fn read_new(&mut self, path: &Path, shaper: &Shaper, now: Instant) {
        let mut buf = Vec::new();
        if let Ok(n) = self.file.read_to_end(&mut buf) {
            self.offset += n as u64;
        }
        let mut logs = Vec::new();
        for line in split_lines(&mut self.pending, &buf) {
            logs.extend(self.pipeline.push(line, now));
        }
        logs.extend(self.pipeline.flush_due(now));
        emit(&logs, path, shaper);
    }

    /// Go's `DidRotate`: the path now holds another file, or one shorter than what was read.
    fn did_rotate(&self, path: &Path) -> std::io::Result<bool> {
        let current = File::open(path)?.metadata()?;
        let Ok(tailed) = self.file.metadata() else {
            return Ok(true);
        };
        let recreated = current.dev() != tailed.dev() || current.ino() != tailed.ino();
        Ok(recreated || current.len() < self.offset)
    }

    fn stop(mut self, path: &Path, shaper: &Shaper) {
        emit(&self.pipeline.flush(), path, shaper);
    }
}

fn emit(logs: &[Log], path: &Path, shaper: &Shaper) {
    for log in logs {
        shaper.handle(&log.content, Origin::File(path, &log.tags));
    }
}

/// Go's `FileProvider.CollectFiles` and `addFilesToTailList` for one source: the path itself if
/// it is a file, else the regular files matching the glob, ordered, at most `limit`.
fn files_to_tail(pattern: &str, by_mod_time: bool, limit: usize) -> Vec<PathBuf> {
    let path = Path::new(pattern);
    let mut files = if path.is_file() {
        vec![path.to_path_buf()]
    } else if pattern.contains(['*', '?', '[']) {
        let mut files = matching(pattern);
        if by_mod_time {
            order_by_mod_time(&mut files);
        } else {
            order_by_name(&mut files);
        }
        files
    } else {
        Vec::new()
    };
    files.truncate(limit);
    files
}

/// Regular files matching the glob, in Go's `filepath.Glob` (lexical) order.
fn matching(pattern: &str) -> Vec<PathBuf> {
    match glob::glob(pattern) {
        Ok(paths) => paths.flatten().filter(|p| p.is_file()).collect(),
        Err(e) => {
            debug!("datadog-init: bad log path {pattern}: {e}");
            Vec::new()
        }
    }
}

/// Go's reverse lexicographical ordering: the list reversed, then a stable sort by file name,
/// descending.
fn order_by_name(files: &mut [PathBuf]) {
    files.reverse();
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
}

/// Newest modification time first; a file that can't be read goes last.
fn order_by_mod_time(files: &mut [PathBuf]) {
    files.sort_by_cached_key(|p| {
        std::cmp::Reverse(
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH),
        )
    });
}

/// Starts tailing the files that match now (from their end), then tails and scans in the
/// background.
pub fn start(pattern: &str, config: Config, shaper: Arc<Shaper>) {
    let mut active: HashMap<PathBuf, Tailed> = HashMap::new();
    for path in files_to_tail(pattern, config.by_mod_time, config.open_files_limit) {
        if let Some(t) = Tailed::open(&path, true, &config.multiline) {
            active.insert(path, t);
        }
    }
    let pattern = pattern.to_string();
    tokio::spawn(async move {
        let mut rotated: Vec<(PathBuf, Tailed, Instant)> = Vec::new();
        let mut last_scan = Instant::now();
        let mut tick = tokio::time::interval(READ_INTERVAL);
        loop {
            tick.tick().await;
            let now = Instant::now();
            if now.duration_since(last_scan) >= config.scan_period {
                last_scan = now;
                scan(&pattern, &config, &mut active, &mut rotated, &shaper, now);
            }
            for (path, t) in &mut active {
                t.read_new(path, &shaper, now);
            }
            for (path, t, _) in &mut rotated {
                t.read_new(path, &shaper, now);
            }
            let (done, draining) = std::mem::take(&mut rotated)
                .into_iter()
                .partition(|(_, _, since)| now.duration_since(*since) >= config.close_timeout);
            rotated = draining;
            for (path, t, _) in done {
                t.stop(&path, &shaper);
            }
        }
    });
}

/// Go's `resolveActiveTailers`.
fn scan(
    pattern: &str,
    config: &Config,
    active: &mut HashMap<PathBuf, Tailed>,
    rotated: &mut Vec<(PathBuf, Tailed, Instant)>,
    shaper: &Shaper,
    now: Instant,
) {
    let files = files_to_tail(pattern, config.by_mod_time, config.open_files_limit);
    let mut keep = HashSet::new();
    for path in &files {
        let Some(t) = active.get(path) else {
            continue;
        };
        match t.did_rotate(path) {
            Err(e) => debug!(
                "datadog-init: rotation check failed for {}: {e}",
                path.display()
            ),
            Ok(false) => {
                keep.insert(path.clone());
            }
            Ok(true) => {
                debug!("datadog-init: log rotation happened to {}", path.display());
                if let Some(old) = active.remove(path) {
                    rotated.push((path.clone(), old, now));
                }
                if let Some(t) = Tailed::open(path, false, &config.multiline) {
                    active.insert(path.clone(), t);
                    keep.insert(path.clone());
                }
            }
        }
    }
    let stopped: Vec<PathBuf> = active
        .keys()
        .filter(|p| !keep.contains(*p))
        .cloned()
        .collect();
    for path in stopped {
        if let Some(t) = active.remove(&path) {
            t.stop(&path, shaper);
        }
    }
    for path in files {
        if !active.contains_key(&path)
            && let Some(t) = Tailed::open(&path, false, &config.multiline)
        {
            active.insert(path, t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_from_env() {
        // (env, open files limit, by modification time, close timeout)
        type Case<'a> = (&'a [(&'a str, &'a str)], usize, bool, u64);
        let cases: [Case; 5] = [
            (&[], 500, false, 60),
            (&[("DD_LOGS_CONFIG_OPEN_FILES_LIMIT", "2")], 2, false, 60),
            (&[("DD_LOGS_CONFIG_OPEN_FILES_LIMIT", "lots")], 0, false, 60),
            (
                &[(
                    "DD_LOGS_CONFIG_FILE_WILDCARD_SELECTION_MODE",
                    "by_modification_time",
                )],
                500,
                true,
                60,
            ),
            (
                &[
                    ("DD_LOGS_CONFIG_FILE_WILDCARD_SELECTION_MODE", "newest"),
                    ("DD_LOGS_CONFIG_CLOSE_TIMEOUT", "5"),
                ],
                500,
                false,
                5,
            ),
        ];
        for (env, limit, by_mod_time, close) in cases {
            let get = |k: &str| {
                env.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_string())
            };
            let c = Config::from_env(&get);
            assert_eq!(
                (c.open_files_limit, c.by_mod_time, c.close_timeout),
                (limit, by_mod_time, Duration::from_secs(close)),
                "{env:?}"
            );
        }
    }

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

    #[test]
    fn orders_by_name_like_go() {
        let mut files: Vec<PathBuf> = ["/tmp/1/2017.log", "/tmp/1/2018.log", "/tmp/2/2018.log"]
            .iter()
            .map(PathBuf::from)
            .collect();
        order_by_name(&mut files);
        assert_eq!(
            files,
            ["/tmp/2/2018.log", "/tmp/1/2018.log", "/tmp/1/2017.log"].map(PathBuf::from)
        );
    }

    #[test]
    fn picks_files_and_detects_rotation() {
        let dir = std::env::temp_dir().join(format!("dd-tailer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["c.log", "a.log", "b.log"] {
            std::fs::write(dir.join(name), "x\n").unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        let pattern = format!("{}/*.log", dir.display());
        let names = |by_mod_time| -> Vec<String> {
            files_to_tail(&pattern, by_mod_time, 2)
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(names(false), ["c.log", "b.log"]);
        assert_eq!(names(true), ["b.log", "a.log"]);
        assert!(files_to_tail(&format!("{}/none.log", dir.display()), false, 2).is_empty());

        let path = dir.join("a.log");
        let settings = Arc::new(Settings::from_env(&|_: &str| None));
        let t = Tailed::open(&path, true, &settings).unwrap();
        assert!(!t.did_rotate(&path).unwrap());
        std::fs::rename(&path, dir.join("a.log.1")).unwrap();
        std::fs::write(&path, "x\n").unwrap();
        assert!(t.did_rotate(&path).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
