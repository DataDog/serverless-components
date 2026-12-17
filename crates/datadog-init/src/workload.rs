// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Detects which cloud workload the agent runs in.

use crate::gcp::GcpMetadata;

/// The cloud workload, detected from environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workload {
    MicroVm,
    /// `gcp` is filled in by `resolve_gcp` (the metadata server lookup) after detection.
    CloudRun {
        function: bool,
        gcp: GcpMetadata,
    },
    /// `gcp` is filled in by `resolve_gcp`, as for Cloud Run.
    CloudRunJob {
        gcp: GcpMetadata,
    },
    ContainerApp {
        name: String,
    },
    AppService,
    Local,
}

/// The agent's own metric names. `start` and `shutdown` list the current name first, then the
/// legacy one, which carries the DogStatsD tags instead of the enhanced ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricNames {
    pub start: Vec<String>,
    pub shutdown: Vec<String>,
    pub usage: String,
    pub cpu_usage: String,
    pub cpu_limit: String,
    /// Cloud Run jobs: at shutdown, send `task.duration` and `task.ended` (`JOB_TASK_PREFIX`).
    pub job_task: bool,
}

/// Go's Cloud Run jobs task metrics: `started`, `duration` (ms) and `ended`.
pub const JOB_TASK_PREFIX: &str = "gcp.run.job.enhanced.task.";

impl Workload {
    /// Detects the workload from a variable lookup. Like Go's `GetCloudServiceType`, the first
    /// match wins and each test is presence only, so an empty value counts.
    pub fn detect(get: impl Fn(&str) -> Option<String>) -> Workload {
        let set = |k: &str| get(k).is_some();
        if set("AWS_LAMBDA_MICROVM_IMAGE_ARN") {
            Workload::MicroVm
        } else if set("K_SERVICE") {
            Workload::CloudRun {
                function: set("FUNCTION_TARGET"),
                gcp: GcpMetadata::default(),
            }
        } else if set("CLOUD_RUN_JOB") {
            Workload::CloudRunJob {
                gcp: GcpMetadata::default(),
            }
        } else if let Some(name) = get("CONTAINER_APP_NAME") {
            Workload::ContainerApp { name }
        } else if set("WEBSITE_STACK") {
            Workload::AppService
        } else {
            Workload::Local
        }
    }

    /// Looks up the GCP metadata for Cloud Run and Cloud Run jobs, once, as Go's first
    /// `GetTags` does.
    pub async fn resolve_gcp(&mut self, base: &str) {
        if let Workload::CloudRun { gcp, .. } | Workload::CloudRunJob { gcp } = self {
            *gcp = crate::gcp::fetch(base).await;
        }
    }

    pub fn app_name(&self) -> Option<String> {
        match self {
            Workload::ContainerApp { name } => Some(name.clone()),
            _ => None,
        }
    }

    /// Go's `GetDefaultLogsSource`, used when `DD_SOURCE` is unset.
    pub fn default_logs_source(&self) -> &'static str {
        match self {
            Workload::MicroVm => "lambdamicrovm",
            Workload::CloudRun { .. } | Workload::CloudRunJob { .. } => "cloudrun",
            Workload::ContainerApp { .. } => "containerapp",
            Workload::AppService => "appservice",
            Workload::Local => "unknown",
        }
    }

    /// The names of the agent's own metrics: Go's `GetMetricPrefix`, `GetUsageMetricSuffix`
    /// and each workload's start and shutdown metrics.
    pub fn metric_names(&self) -> MetricNames {
        let (prefix, legacy, suffix) = match self {
            Workload::MicroVm => ("aws.lambda.microvm.", None, "instance"),
            Workload::CloudRun { .. } => ("gcp.run.container.", Some("gcp.run."), "instance"),
            Workload::CloudRunJob { .. } => ("gcp.run.container.", None, "instance"),
            Workload::ContainerApp { .. } => (
                "azure.app_containerapps.",
                Some("azure.containerapp."),
                "replica",
            ),
            Workload::AppService => ("azure.app_services.", Some("azure.appservice."), "instance"),
            Workload::Local => ("datadog.serverless_agent.", None, "instance"),
        };
        // Jobs send their own task metrics; MicroVM sends none.
        let start_shutdown = !matches!(self, Workload::MicroVm | Workload::CloudRunJob { .. });
        let both = |metric: &str| {
            let mut names = Vec::new();
            if start_shutdown {
                names.push(format!("{prefix}enhanced.{metric}"));
                names.extend(legacy.map(|l| format!("{l}enhanced.{metric}")));
            }
            names
        };
        let job = matches!(self, Workload::CloudRunJob { .. });
        MetricNames {
            start: if job {
                vec![format!("{JOB_TASK_PREFIX}started")]
            } else {
                both("cold_start")
            },
            shutdown: both("shutdown"),
            job_task: job,
            usage: format!("{prefix}enhanced.{suffix}"),
            cpu_usage: format!("{prefix}enhanced.cpu.usage"),
            cpu_limit: format!("{prefix}enhanced.cpu.limit"),
        }
    }

    /// Whether workload init exits fatally. Container Apps needs `DD_AZURE_SUBSCRIPTION_ID` and
    /// `DD_AZURE_RESOURCE_GROUP` to be present (empty passes). Go only runs init when the
    /// trimmed `DD_API_KEY` is not empty.
    pub fn init_fails(&self, get: impl Fn(&str) -> Option<String>) -> bool {
        let has_api_key = get("DD_API_KEY").is_some_and(|k| !k.trim().is_empty());
        matches!(self, Workload::ContainerApp { .. })
            && has_api_key
            && (get("DD_AZURE_SUBSCRIPTION_ID").is_none()
                || get("DD_AZURE_RESOURCE_GROUP").is_none())
    }

    /// Go's error for any architecture but amd64, except on MicroVM. `arch` is a Rust
    /// architecture name (`std::env::consts::ARCH`); the message uses Go's name for it.
    pub fn unsupported_arch_message(&self, arch: &str) -> Option<String> {
        let go_arch = match arch {
            "x86_64" => return None,
            "aarch64" => "arm64",
            "x86" => "386",
            other => other,
        };
        if *self == Workload::MicroVm {
            return None;
        }
        Some(format!(
            "serverless-init is running on an unsupported architecture ({go_arch}). Monitoring may behave unexpectedly."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn lookup(env: &BTreeMap<String, String>) -> impl Fn(&str) -> Option<String> + '_ {
        |k| env.get(k).cloned()
    }

    fn env(vars: &[(&str, &str)]) -> BTreeMap<String, String> {
        vars.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Go's names for the workloads in `cases/workloads.detect-precedence.yaml`.
    fn go_name(w: &Workload) -> &'static str {
        match w {
            Workload::MicroVm => "microvm",
            Workload::CloudRun {
                function: false, ..
            } => "cloud_run",
            Workload::CloudRun { function: true, .. } => "cloud_run_function",
            Workload::CloudRunJob { .. } => "cloud_run_job",
            Workload::ContainerApp { .. } => "container_app",
            Workload::AppService => "app_service",
            Workload::Local => "local",
        }
    }

    #[test]
    fn detect() {
        let cases: [(&[(&str, &str)], &str); 4] = [
            (&[], "local"),
            (&[("CONTAINER_APP_NAME", "")], "container_app"),
            (
                &[("CLOUD_RUN_JOB", ""), ("CONTAINER_APP_NAME", "app")],
                "cloud_run_job",
            ),
            (&[("WEBSITE_STACK", "NODE")], "app_service"),
        ];
        for (vars, want) in cases {
            let vars = env(vars);
            assert_eq!(go_name(&Workload::detect(lookup(&vars))), want, "{vars:?}");
        }
    }

    #[test]
    fn detect_precedence_cases() {
        for c in crate::cases::load("workloads.detect-precedence") {
            let got = go_name(&Workload::detect(lookup(&c.input.env)));
            assert_eq!(got, c.expected["workload"].as_str().unwrap(), "{}", c.name);
        }
    }

    #[test]
    fn init_fails() {
        const ACA: (&str, &str) = ("CONTAINER_APP_NAME", "app");
        let cases: [(&[(&str, &str)], bool); 4] = [
            (
                &[ACA, ("DD_API_KEY", "k"), ("DD_AZURE_RESOURCE_GROUP", "rg")],
                true,
            ),
            (
                &[
                    ACA,
                    ("DD_API_KEY", "k"),
                    ("DD_AZURE_SUBSCRIPTION_ID", ""),
                    ("DD_AZURE_RESOURCE_GROUP", ""),
                ],
                false,
            ),
            (&[ACA, ("DD_API_KEY", " ")], false),
            (&[("DD_API_KEY", "k")], false),
        ];
        for (vars, want) in cases {
            let vars = env(vars);
            let w = Workload::detect(lookup(&vars));
            assert_eq!(w.init_fails(lookup(&vars)), want, "{vars:?}");
        }
    }

    #[test]
    fn container_app_required_settings_cases() {
        for c in crate::cases::load("workloads.container-app-required-settings") {
            let mut vars = c.input.env.clone();
            vars.insert("CONTAINER_APP_NAME".to_string(), "app".to_string());
            let w = Workload::detect(lookup(&vars));
            let want = c.expected["fatal"].as_bool().unwrap();
            assert_eq!(w.init_fails(lookup(&vars)), want, "{}", c.name);
        }
    }

    #[test]
    fn metric_names() {
        let aca = Workload::ContainerApp {
            name: "a".to_string(),
        };
        // (workload, start, shutdown, usage, default logs source)
        let cases: [(Workload, &[&str], &[&str], &str, &str); 5] = [
            (
                Workload::AppService,
                &[
                    "azure.app_services.enhanced.cold_start",
                    "azure.appservice.enhanced.cold_start",
                ],
                &[
                    "azure.app_services.enhanced.shutdown",
                    "azure.appservice.enhanced.shutdown",
                ],
                "azure.app_services.enhanced.instance",
                "appservice",
            ),
            (
                aca,
                &[
                    "azure.app_containerapps.enhanced.cold_start",
                    "azure.containerapp.enhanced.cold_start",
                ],
                &[
                    "azure.app_containerapps.enhanced.shutdown",
                    "azure.containerapp.enhanced.shutdown",
                ],
                "azure.app_containerapps.enhanced.replica",
                "containerapp",
            ),
            (
                Workload::Local,
                &["datadog.serverless_agent.enhanced.cold_start"],
                &["datadog.serverless_agent.enhanced.shutdown"],
                "datadog.serverless_agent.enhanced.instance",
                "unknown",
            ),
            (
                Workload::MicroVm,
                &[],
                &[],
                "aws.lambda.microvm.enhanced.instance",
                "lambdamicrovm",
            ),
            (
                Workload::CloudRunJob {
                    gcp: GcpMetadata::default(),
                },
                &["gcp.run.job.enhanced.task.started"],
                &[],
                "gcp.run.container.enhanced.instance",
                "cloudrun",
            ),
        ];
        for (w, start, shutdown, usage, source) in cases {
            let names = w.metric_names();
            assert_eq!(w.default_logs_source(), source, "{w:?}");
            assert_eq!(names.start, start, "{w:?}");
            assert_eq!(names.shutdown, shutdown, "{w:?}");
            assert_eq!(names.usage, usage, "{w:?}");
        }
    }

    #[test]
    fn unsupported_arch_message() {
        let msg = |a: &str| {
            format!(
                "serverless-init is running on an unsupported architecture ({a}). Monitoring may behave unexpectedly."
            )
        };
        let cases = [
            (Workload::Local, "x86_64", None),
            (Workload::Local, "aarch64", Some(msg("arm64"))),
            (Workload::AppService, "x86", Some(msg("386"))),
            (Workload::MicroVm, "aarch64", None),
        ];
        for (w, arch, want) in cases {
            assert_eq!(w.unsupported_arch_message(arch), want, "{w:?} {arch}");
        }
    }
}
