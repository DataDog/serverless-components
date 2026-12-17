// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The process's own cgroup CPU stats, like Go's `cgroups.NewSelfReader("/proc", true)` in a
//! container: the cgroup mounts under `/sys` are the process's own cgroup (v1 or v2).

use std::collections::{HashMap, HashSet};

/// Reads a file's contents, or `None` if it can't.
pub type Read<'a> = &'a dyn Fn(&str) -> Option<String>;

#[derive(Debug, PartialEq)]
pub enum Cgroup {
    /// Controller name to mount point.
    V1(HashMap<String, String>),
    V2 {
        root: String,
        controllers: HashSet<String>,
    },
}

/// CPU stats in nanoseconds; `cpu_count` is the cpuset's CPU count.
#[derive(Debug, Default, PartialEq)]
pub struct CpuStats {
    pub total: Option<u64>,
    pub cpu_count: Option<u64>,
    pub quota: Option<u64>,
    pub period: Option<u64>,
}

impl Cgroup {
    /// Go's mount discovery: v1 when more than one v1 controller is mounted under `/sys`, v2
    /// when only a cgroup2 mount is found and its `cgroup.controllers` lists any controller.
    pub fn detect(read: Read) -> Option<Cgroup> {
        let mounts = read("/proc/mounts")?;
        let mut v1: HashMap<String, String> = HashMap::new();
        let mut v2 = None;
        for line in mounts.lines() {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            let (Some(path), Some(fs_type)) = (tokens.get(1), tokens.get(2)) else {
                continue;
            };
            if !path.starts_with("/sys") {
                continue;
            }
            if *fs_type == "cgroup" {
                let base = path.rsplit('/').next().unwrap_or_default();
                for target in base.split(',') {
                    let shorter = v1.get(target).is_none_or(|p| path.len() < p.len());
                    if shorter {
                        v1.insert(target.to_string(), path.to_string());
                    }
                }
            } else if *fs_type == "cgroup2" {
                v2 = Some(path.to_string());
            }
        }
        if v1.len() > 1 {
            return Some(Cgroup::V1(v1));
        }
        if !v1.is_empty() {
            return None;
        }
        let root = v2?;
        let controllers: HashSet<String> = read(&format!("{root}/cgroup.controllers"))?
            .split_whitespace()
            .map(str::to_string)
            .collect();
        (!controllers.is_empty()).then_some(Cgroup::V2 { root, controllers })
    }

    /// Go's `GetCPUStats`: `None` when the CPU controllers are missing. Files that can't be
    /// read leave their stat unset.
    pub fn cpu_stats(&self, read: Read) -> Option<CpuStats> {
        let mut stats = CpuStats::default();
        match self {
            Cgroup::V1(mounts) => {
                let cpu = mounts.get("cpu")?;
                let cpuacct = mounts.get("cpuacct")?;
                let file = |dir: &str, name: &str| read(&format!("{dir}/{name}"));
                stats.total = file(cpuacct, "cpuacct.usage").and_then(|v| v.trim().parse().ok());
                stats.period = file(cpu, "cpu.cfs_period_us")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .map(|v| v * 1000);
                stats.quota = file(cpu, "cpu.cfs_quota_us")
                    .and_then(|v| v.trim().parse::<i64>().ok())
                    .filter(|v| *v != -1)
                    .map(|v| (v as u64).wrapping_mul(1000));
                if let Some(cpuset) = mounts.get("cpuset") {
                    stats.cpu_count = file(cpuset, "cpuset.cpus").and_then(|v| cpuset_count(&v));
                }
            }
            Cgroup::V2 { root, controllers } => {
                if !controllers.contains("cpu") {
                    return None;
                }
                let file = |name: &str| read(&format!("{root}/{name}"));
                stats.total = file("cpu.stat").and_then(|s| {
                    s.lines().find_map(|l| {
                        let mut f = l.split_whitespace();
                        (f.next() == Some("usage_usec"))
                            .then(|| f.next()?.parse::<u64>().ok())
                            .flatten()
                            .map(|v| v * 1000)
                    })
                });
                if let Some(line) = file("cpu.max").as_deref().and_then(|s| s.lines().next()) {
                    let mut f = line.split_whitespace();
                    let (limit, period) = (f.next().unwrap_or_default(), f.next());
                    if let Some(period) = period.and_then(|p| p.parse::<u64>().ok()) {
                        stats.period = Some(period * 1000);
                        if limit != "max" {
                            stats.quota = limit.parse::<u64>().ok().map(|v| v * 1000);
                        }
                    }
                }
                if controllers.contains("cpuset") {
                    stats.cpu_count = file("cpuset.cpus.effective").and_then(|v| cpuset_count(&v));
                }
            }
        }
        Some(stats)
    }
}

/// Go's `ParseCPUSetFormat` summed over the file's lines; `None` for a count of 0.
fn cpuset_count(contents: &str) -> Option<u64> {
    let mut count: i64 = 0;
    for line in contents.lines() {
        for part in line.split(',') {
            let ends: Vec<&str> = part.split('-').collect();
            match ends.as_slice() {
                [a, b] => {
                    let n = |s: &str| s.parse::<i64>().unwrap_or(0);
                    count += n(b) - n(a) + 1;
                }
                [_] => count += 1,
                _ => {}
            }
        }
    }
    (count != 0).then_some(count as u64)
}

/// Go's `computeCPULimit` in nanocores: the smaller of the cpuset count (unless it equals the
/// host CPU count) and quota/period, else the host CPU count.
pub fn cpu_limit(stats: &CpuStats, host_cpus: u64) -> f64 {
    let mut limit = stats
        .cpu_count
        .filter(|c| *c != host_cpus)
        .map(|c| c as f64);
    if let (Some(q), Some(p)) = (stats.quota, stats.period) {
        let quota = q as f64 / p as f64;
        if limit.is_none_or(|l| quota < l) {
            limit = Some(quota);
        }
    }
    limit.unwrap_or(host_cpus as f64) * 1e9
}

/// Go's `calculateCPUUsage` in nanocores: `None` without both totals, a positive elapsed
/// time, and a total that grew.
pub fn cpu_usage(current: Option<u64>, previous: Option<u64>, elapsed_secs: f64) -> Option<f64> {
    let (cur, prev) = (current?, previous?);
    (elapsed_secs > 0.0 && cur > prev).then(|| (cur - prev) as f64 / elapsed_secs)
}

/// Go's `HostCPUCount`: the `processor` lines of `/proc/cpuinfo`, else the CPUs this process
/// may use.
pub fn host_cpus(read: Read) -> u64 {
    let n = read("/proc/cpuinfo")
        .map(|s| s.lines().filter(|l| l.starts_with("processor")).count())
        .unwrap_or(0);
    if n > 0 {
        return n as u64;
    }
    std::thread::available_parallelism().map_or(1, |n| n.get() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |p: &str| map.get(p).cloned()
    }

    const V2_MOUNTS: &str = "overlay / overlay rw 0 0\ncgroup /sys/fs/cgroup cgroup2 ro 0 0\n";
    const V1_MOUNTS: &str = "cgroup /sys/fs/cgroup/cpu,cpuacct cgroup ro 0 0\n\
        cgroup /sys/fs/cgroup/cpuset cgroup ro 0 0\n\
        cgroup /sys/fs/cgroup/memory cgroup ro 0 0\n";

    #[test]
    fn detect() {
        let v1 = |pairs: &[(&str, &str)]| {
            Cgroup::V1(
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        };
        let cases: [(&str, Vec<(&str, &str)>, Option<Cgroup>); 6] = [
            (
                "v2",
                vec![
                    ("/proc/mounts", V2_MOUNTS),
                    ("/sys/fs/cgroup/cgroup.controllers", "cpuset cpu io\n"),
                ],
                Some(Cgroup::V2 {
                    root: "/sys/fs/cgroup".into(),
                    controllers: ["cpuset", "cpu", "io"].map(String::from).into(),
                }),
            ),
            (
                "v2 with no controllers",
                vec![
                    ("/proc/mounts", V2_MOUNTS),
                    ("/sys/fs/cgroup/cgroup.controllers", "\n"),
                ],
                None,
            ),
            (
                "v1",
                vec![("/proc/mounts", V1_MOUNTS)],
                Some(v1(&[
                    ("cpu", "/sys/fs/cgroup/cpu,cpuacct"),
                    ("cpuacct", "/sys/fs/cgroup/cpu,cpuacct"),
                    ("cpuset", "/sys/fs/cgroup/cpuset"),
                    ("memory", "/sys/fs/cgroup/memory"),
                ])),
            ),
            (
                "one v1 controller is not enough",
                vec![(
                    "/proc/mounts",
                    "cgroup /sys/fs/cgroup/memory cgroup ro 0 0\ncgroup /sys/fs/cgroup cgroup2 ro 0 0\n",
                )],
                None,
            ),
            (
                "mounts outside /sys",
                vec![("/proc/mounts", "cgroup /host/cgroup cgroup2 ro 0 0\n")],
                None,
            ),
            ("no /proc/mounts", vec![], None),
        ];
        for (name, pairs, want) in cases {
            assert_eq!(Cgroup::detect(&files(&pairs)), want, "{name}");
        }
    }

    #[test]
    fn cpu_stats() {
        let v2 = |controllers: &[&str]| Cgroup::V2 {
            root: "/sys/fs/cgroup".into(),
            controllers: controllers.iter().map(|s| s.to_string()).collect(),
        };
        let v1 = Cgroup::V1(
            [("cpu", "/c"), ("cpuacct", "/c"), ("cpuset", "/s")]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        );
        let v2_files = [
            (
                "/sys/fs/cgroup/cpu.stat",
                "usage_usec 1500\nuser_usec 1000\n",
            ),
            ("/sys/fs/cgroup/cpu.max", "50000 100000\n"),
            ("/sys/fs/cgroup/cpuset.cpus.effective", "0-3,6\n"),
        ];
        let stats = |total, cpu_count, quota, period| {
            Some(CpuStats {
                total,
                cpu_count,
                quota,
                period,
            })
        };
        let cases: [(&str, Cgroup, Vec<(&str, &str)>, Option<CpuStats>); 7] = [
            (
                "v2",
                v2(&["cpu", "cpuset"]),
                v2_files.to_vec(),
                stats(
                    Some(1_500_000),
                    Some(5),
                    Some(50_000_000),
                    Some(100_000_000),
                ),
            ),
            (
                "v2 without cpuset",
                v2(&["cpu"]),
                v2_files.to_vec(),
                stats(Some(1_500_000), None, Some(50_000_000), Some(100_000_000)),
            ),
            (
                "v2 without cpu",
                v2(&["cpuset", "memory"]),
                v2_files.to_vec(),
                None,
            ),
            (
                "v2 no quota",
                v2(&["cpu"]),
                vec![("/sys/fs/cgroup/cpu.max", "max 100000\n")],
                stats(None, None, None, Some(100_000_000)),
            ),
            (
                "v1",
                v1,
                vec![
                    ("/c/cpuacct.usage", "12345\n"),
                    ("/c/cpu.cfs_period_us", "100000\n"),
                    ("/c/cpu.cfs_quota_us", "200000\n"),
                    ("/s/cpuset.cpus", "0,2\n"),
                ],
                stats(Some(12345), Some(2), Some(200_000_000), Some(100_000_000)),
            ),
            (
                "v1 unlimited quota",
                Cgroup::V1(
                    [("cpu", "/c"), ("cpuacct", "/c")]
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                ),
                vec![
                    ("/c/cpu.cfs_period_us", "100000\n"),
                    ("/c/cpu.cfs_quota_us", "-1\n"),
                ],
                stats(None, None, None, Some(100_000_000)),
            ),
            (
                "v1 without cpuacct",
                Cgroup::V1(
                    [("cpu", "/c"), ("memory", "/m")]
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                ),
                vec![],
                None,
            ),
        ];
        for (name, cgroup, pairs, want) in cases {
            assert_eq!(cgroup.cpu_stats(&files(&pairs)), want, "{name}");
        }
    }

    #[test]
    fn cpuset_count() {
        let cases = [
            ("0-3", Some(4)),
            ("0,1,5-8", Some(6)),
            ("2", Some(1)),
            ("0-1\n4-5\n", Some(4)),
            ("", None),
        ];
        for (line, want) in cases {
            assert_eq!(super::cpuset_count(line), want, "{line:?}");
        }
    }

    #[test]
    fn cpu_limit() {
        let s = |cpu_count, quota, period| CpuStats {
            total: None,
            cpu_count,
            quota,
            period,
        };
        // Cases from Go's TestComputeCPULimit.
        let cases = [
            ("quota", s(None, Some(50), Some(100)), 4, 0.5e9),
            ("cpuset", s(Some(2), None, None), 4, 2e9),
            ("cpuset equal to host", s(Some(4), None, None), 4, 4e9),
            (
                "quota below cpuset",
                s(Some(2), Some(150), Some(100)),
                4,
                1.5e9,
            ),
            (
                "cpuset below quota",
                s(Some(2), Some(300), Some(100)),
                4,
                2e9,
            ),
            ("host", s(None, None, Some(100)), 8, 8e9),
        ];
        for (name, stats, host, want) in cases {
            assert_eq!(super::cpu_limit(&stats, host), want, "{name}");
        }
    }

    #[test]
    fn cpu_usage() {
        let cases = [
            (
                "rate",
                Some(3_000_000_000),
                Some(1_000_000_000),
                2.0,
                Some(1e9),
            ),
            ("first sample", Some(5), None, 3.0, None),
            ("no current", None, Some(5), 3.0, None),
            ("no growth", Some(5), Some(5), 3.0, None),
            ("went down", Some(4), Some(5), 3.0, None),
            ("no time passed", Some(9), Some(5), 0.0, None),
        ];
        for (name, cur, prev, secs, want) in cases {
            assert_eq!(super::cpu_usage(cur, prev, secs), want, "{name}");
        }
    }

    #[test]
    fn host_cpus() {
        let info = "processor\t: 0\nmodel name\t: x\n\nprocessor\t: 1\n";
        assert_eq!(super::host_cpus(&files(&[("/proc/cpuinfo", info)])), 2);
    }
}
