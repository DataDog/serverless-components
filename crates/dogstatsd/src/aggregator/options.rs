// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Opt-in Go Agent aggregator behaviors. `AggregatorOptions::default()` keeps the crate's own
//! behavior, so existing users see no change.

pub use datadog_protos::metrics::Origin;

/// How the aggregator flushes, beyond its defaults.
#[derive(Debug, Clone, Default)]
pub struct AggregatorOptions {
    /// The Go Agent's counter zeros: a count gets a 0 point in each flushed 10 s bucket where it
    /// had no sample, until `COUNTER_EXPIRY_SECS` after its last sample.
    pub count_zeros: bool,
    /// One origin for every metric, chosen by the caller, instead of reading it from tags and
    /// name prefixes (`Metric::find_origin`).
    pub fixed_origins: Option<FixedOrigins>,
    /// Which histogram aggregates and percentiles are sent.
    pub histogram: HistogramConfig,
}

/// The Go Agent's serverless DogStatsD source: one origin for custom metrics, and one for
/// metrics whose names start with `runtime.`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FixedOrigins {
    pub custom: Origin,
    pub runtime: Origin,
}

impl FixedOrigins {
    /// The origin of a metric named `name`.
    #[must_use]
    pub fn of(&self, name: &str) -> Origin {
        if name.starts_with("runtime.") {
            self.runtime.clone()
        } else {
            self.custom.clone()
        }
    }
}

/// The Go Agent's `histogram_aggregates` and `histogram_percentiles`.
#[derive(Debug, Clone, PartialEq)]
pub struct HistogramConfig {
    /// Aggregate names, in order. Unknown names are skipped at flush, as Go does.
    pub aggregates: Vec<String>,
    /// Percentiles in the 0-100 range, sorted.
    pub percentiles: Vec<u32>,
}

impl Default for HistogramConfig {
    /// Go's defaults: `max median avg count` and `0.95`.
    fn default() -> Self {
        HistogramConfig {
            aggregates: ["max", "median", "avg", "count"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            percentiles: vec![95],
        }
    }
}

impl HistogramConfig {
    /// Builds the config from Go's settings: aggregate names as given, and percentiles as
    /// strings between 0 and 1 (`"0.95"` is 95); others are skipped. `None` keeps the default.
    #[must_use]
    pub fn new(aggregates: Option<Vec<String>>, percentiles: Option<Vec<String>>) -> Self {
        let default = HistogramConfig::default();
        let mut percentiles = percentiles.map_or(default.percentiles, |p| parse_percentiles(&p));
        percentiles.sort_unstable();
        HistogramConfig {
            aggregates: aggregates.unwrap_or(default.aggregates),
            percentiles,
        }
    }
}

/// Go's `metrics.ParsePercentiles`.
fn parse_percentiles(values: &[String]) -> Vec<u32> {
    values
        .iter()
        .filter_map(|p| p.parse::<f64>().ok())
        .filter(|p| (0.0..=1.0).contains(p))
        // Go adds 0.5 before truncating, so 0.29 is 29.
        .map(|p| (p * 100.0 + 0.5) as u32)
        .collect()
}

/// Go's `dogstatsd_expiry_seconds` default: how long after its last sample a count gets zeros.
pub const COUNTER_EXPIRY_SECS: i64 = 300;
/// Go's `dogstatsd_context_expiry_seconds` default: a count's context is forgotten this long
/// after its zeros stop.
pub const CONTEXT_EXPIRY_SECS: i64 = 20;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_config_follows_go() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // (aggregates, percentiles) -> (aggregates, percentiles)
        type Case = (
            Option<Vec<String>>,
            Option<Vec<String>>,
            Vec<String>,
            Vec<u32>,
        );
        let cases: Vec<Case> = vec![
            (None, None, s(&["max", "median", "avg", "count"]), vec![95]),
            (
                Some(s(&["min", "sum"])),
                Some(s(&["0.99", "0.5", "x", "1.5", "0.29"])),
                s(&["min", "sum"]),
                vec![29, 50, 99],
            ),
            (Some(vec![]), Some(vec![]), vec![], vec![]),
        ];
        for (aggregates, percentiles, want_aggregates, want_percentiles) in cases {
            let got = HistogramConfig::new(aggregates.clone(), percentiles.clone());
            assert_eq!(got.aggregates, want_aggregates, "{aggregates:?}");
            assert_eq!(got.percentiles, want_percentiles, "{percentiles:?}");
        }
    }

    #[test]
    fn fixed_origins_pick_runtime_by_name() {
        let origins = FixedOrigins {
            custom: Origin {
                origin_service: 472,
                ..Default::default()
            },
            runtime: Origin {
                origin_service: 474,
                ..Default::default()
            },
        };
        let cases = [
            ("runtime.x", 474),
            ("jvm.x", 472),
            ("datadog.x", 472),
            ("azure.app_containerapps.x", 472),
            ("ns.runtime.x", 472),
        ];
        for (name, want) in cases {
            assert_eq!(origins.of(name).origin_service, want, "{name}");
        }
    }
}
