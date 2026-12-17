// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The rate feedback half of Go's priority sampler (`pkg/trace/sampler/prioritysampler.go`):
//! it counts traces whose priority the tracer set automatically (0 or 1) per service and env,
//! and keeps the `rate_by_service` map the agent returns to tracers. The rates change only
//! when a 5 s bucket rolls over, as in Go, so the first counted trace publishes just the
//! default `service:,env:` rate.

use std::collections::HashMap;

use crate::score_sampler::Sampler;
use crate::signature::{Signature, service_signature_hash};

const DEFAULT_SERVICE_RATE_KEY: &str = "service:,env:";

pub struct PrioritySampler {
    agent_env: String,
    sampler: Sampler,
    /// Go's service key catalog: (service, env) to its signature.
    catalog: HashMap<(String, String), Signature>,
    rates_by_service: HashMap<String, f64>,
    version: String,
    versions: u64,
}

impl PrioritySampler {
    /// Go's `NewPrioritySampler`: `agent_env` is the agent's default env, `target_tps`
    /// `DD_APM_TARGET_TPS` (10), `extra_rate` `DD_APM_EXTRA_SAMPLE_RATE` (1).
    pub fn new(agent_env: &str, target_tps: f64, extra_rate: f64) -> Self {
        PrioritySampler {
            agent_env: agent_env.to_string(),
            sampler: Sampler::new(extra_rate, target_tps),
            catalog: HashMap::new(),
            rates_by_service: HashMap::new(),
            version: String::new(),
            versions: 0,
        }
    }

    /// Go's `PrioritySampler.Sample` bookkeeping for one chunk: chunks with a priority other
    /// than 0 or 1 are not counted. `root_weight` comes from [`weight_root`].
    pub fn count(
        &mut self,
        now_unix_secs: i64,
        priority: i32,
        root_service: &str,
        tracer_env: &str,
        root_weight: f32,
    ) {
        if !(0..=1).contains(&priority) {
            return;
        }
        let env = if tracer_env.is_empty() {
            self.agent_env.as_str()
        } else {
            tracer_env
        };
        let key = (root_service.to_string(), env.to_string());
        let signature = *self
            .catalog
            .entry(key)
            .or_insert_with(|| service_signature_hash(root_service, env));
        if self
            .sampler
            .count_weighted_sig(now_unix_secs, signature, root_weight)
        {
            self.update_rates(now_unix_secs);
        }
    }

    /// The `rate_by_service` map the agent answers tracers with (empty until the first
    /// counted trace).
    pub fn rates_by_service(&self) -> &HashMap<String, f64> {
        &self.rates_by_service
    }

    /// Go's rates version (`Datadog-Rates-Payload-Version`), "" until rates are first set.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Go's `updateRates`: catalog.ratesByService, then RateByService.SetAll.
    fn update_rates(&mut self, now_unix_secs: i64) {
        let (rates, default_rate) = self.sampler.get_all_signature_sample_rates();
        let mut rbs: HashMap<String, f64> = HashMap::with_capacity(rates.len() + 1);
        self.catalog.retain(|(name, env), sig| {
            let Some(&rate) = rates.get(sig) else {
                return false;
            };
            rbs.insert(format!("service:{name},env:{env}"), rate.clamp(0.0, 1.0));
            if *env == self.agent_env {
                rbs.insert(format!("service:{name},env:"), rate.clamp(0.0, 1.0));
            }
            true
        });
        rbs.insert(
            DEFAULT_SERVICE_RATE_KEY.to_string(),
            default_rate.clamp(0.0, 1.0),
        );
        if rbs != self.rates_by_service {
            self.versions += 1;
            self.version = format!("{now_unix_secs:x}-{:x}", self.versions);
            self.rates_by_service = rbs;
        }
    }
}

/// Go's `weightRoot`: 1 / (`_dd1.sr.rapre` * `_sample_rate`), each ignored unless in (0, 1].
pub fn weight_root(sample_rate: Option<f64>, pre_sampler_rate: Option<f64>) -> f32 {
    let valid = |r: Option<f64>| match r {
        Some(r) if r > 0.0 && r <= 1.0 => r,
        _ => 1.0,
    };
    let w = (1.0 / (valid(pre_sampler_rate) * valid(sample_rate))) as f32;
    if w.is_infinite() { 1.0 } else { w }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_700_000_000; // a multiple of 5: the start of a bucket

    #[test]
    fn rates_by_service_follow_go() {
        struct Case {
            name: &'static str,
            // (seconds after T0, priority, service, tracer env)
            traces: &'static [(i64, i32, &'static str, &'static str)],
            want: &'static [(&'static str, f64)],
        }
        let cases = [
            Case {
                name: "nothing counted",
                traces: &[],
                want: &[],
            },
            Case {
                name: "user priorities are not counted",
                traces: &[(0, -1, "a", ""), (0, 2, "a", "")],
                want: &[],
            },
            Case {
                name: "first counted trace publishes only the default rate",
                traces: &[(0, 0, "a", ""), (1, 1, "a", ""), (2, 1, "b", "prod")],
                want: &[("service:,env:", 1.0)],
            },
            Case {
                name: "next bucket adds each service, empty env for the agent env",
                traces: &[(0, 1, "a", ""), (1, 1, "b", "prod"), (5, 1, "a", "")],
                want: &[
                    ("service:,env:", 1.0),
                    ("service:a,env:none", 1.0),
                    ("service:a,env:", 1.0),
                    ("service:b,env:prod", 1.0),
                ],
            },
        ];
        for c in cases {
            let mut s = PrioritySampler::new("none", 10.0, 1.0);
            for &(at, prio, svc, env) in c.traces {
                s.count(T0 + at, prio, svc, env, 1.0);
            }
            let want: HashMap<String, f64> =
                c.want.iter().map(|(k, v)| (k.to_string(), *v)).collect();
            assert_eq!(s.rates_by_service(), &want, "{}", c.name);
            assert_eq!(s.version().is_empty(), want.is_empty(), "{}", c.name);
        }
    }

    #[test]
    fn weight_root_follows_go() {
        let cases = [
            (None, None, 1.0),
            (Some(0.5), None, 2.0),
            (Some(0.5), Some(0.5), 4.0),
            (Some(0.0), Some(2.0), 1.0),
            (Some(f64::NAN), None, 1.0),
        ];
        for (rate, pre, want) in cases {
            assert_eq!(weight_root(rate, pre), want, "{rate:?} {pre:?}");
        }
    }
}
