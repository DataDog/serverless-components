// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Builds the tags that go on every span, like Go's `configureTags` (cmd/serverless-init/main.go).

use std::collections::HashMap;

use crate::gcp::GcpMetadata;
use crate::workload::Workload;

/// The build's version, set at compile time by `DD_SERVERLESS_INIT_VERSION` (as serverless-init-ci
/// passes it), like Go's `currentExtensionVersion`, which defaults to `xxx`.
pub(crate) const VERSION: &str = match option_env!("DD_SERVERLESS_INIT_VERSION") {
    Some(v) => v,
    None => "xxx",
};

/// Unified service tags, configured tags (`DD_TAGS`, then `DD_EXTRA_TAGS`) and cloud tags,
/// later ones winning, plus the version tag for the mode.
pub fn trace_tags(
    workload: &Workload,
    sidecar: bool,
    get: impl Fn(&str) -> Option<String>,
) -> HashMap<String, String> {
    let mut tags = unified_service_tags(&get);
    tags.extend(configured_tags(&get));
    tags.extend(cloud_tags(workload, &get));
    let version_key = if sidecar {
        "_dd.datadog_sidecar_version"
    } else {
        "_dd.datadog_init_version"
    };
    tags.insert(version_key.to_string(), VERSION.to_string());
    tags
}

/// Go's `MakeTraceAgentTags`: the span tags, plus `_dd.compute_stats:1` (ask the backend to
/// compute stats) when `DD_SERVERLESS_INIT_ENABLE_BACKEND_TRACE_STATS` parses as true.
pub fn trace_agent_tags(
    mut tags: HashMap<String, String>,
    get: impl Fn(&str) -> Option<String>,
) -> HashMap<String, String> {
    if crate::metrics::parse_bool(get("DD_SERVERLESS_INIT_ENABLE_BACKEND_TRACE_STATS").as_deref()) {
        tags.insert("_dd.compute_stats".to_string(), "1".to_string());
    }
    tags
}

/// Go's `FunctionTags`: unified service tags and configured tags, no cloud or version tags.
/// The trace agent sends them sorted as the tracer payload's `_dd.tags.function`.
pub fn function_tags(get: impl Fn(&str) -> Option<String>) -> HashMap<String, String> {
    let mut tags = unified_service_tags(&get);
    tags.extend(configured_tags(&get));
    tags
}

/// Go's high-cardinality tags, kept off the agent's DogStatsD tags (`MakeMetricAgentTags`).
const HIGH_CARDINALITY: [&str; 11] = [
    "container_id",
    "gcr.container_id",
    "gcrfx.container_id",
    "replica_name",
    "aca.replica.name",
    "gcrj.execution_name",
    "gcrj.container_id",
    "gcrj.task_index",
    "gcrj.task_attempt",
    "gcrj.task_count",
    "instance",
];

/// The tag sets for metrics, like Go's `configureTags` and `metrics.Tags`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricTags {
    /// DogStatsD metrics and the legacy-named start/shutdown metrics: the span tags without
    /// the high-cardinality ones.
    pub dogstatsd: HashMap<String, String>,
    /// Enhanced metrics: unified service tags, configured tags, then the workload's base set.
    pub enhanced: HashMap<String, String>,
    /// The usage metric: unified service tags (from `DD_*` only), then the workload's usage set.
    pub usage: HashMap<String, String>,
}

impl MetricTags {
    pub fn new(
        workload: &Workload,
        sidecar: bool,
        get: impl Fn(&str) -> Option<String>,
    ) -> MetricTags {
        let mut dogstatsd = trace_tags(workload, sidecar, &get);
        dogstatsd.retain(|k, _| !HIGH_CARDINALITY.contains(&k.as_str()));

        let (base, usage_set) = enhanced_sets(workload, &cloud_tags(workload, &get));
        let mut enhanced = unified_service_tags(&get);
        enhanced.extend(configured_tags(&get));
        enhanced.extend(base);
        let mut usage = unified_service_tags(&get);
        usage.extend(usage_set);

        let version_key = if sidecar {
            "datadog_sidecar_version"
        } else {
            "datadog_init_version"
        };
        for set in [&mut enhanced, &mut usage] {
            set.insert(version_key.to_string(), VERSION.to_string());
            set.insert("sidecar".to_string(), sidecar.to_string());
        }
        MetricTags {
            dogstatsd,
            enhanced,
            usage,
        }
    }
}

/// Go's `GetEnhancedMetricTags`: the workload's base set and usage set, built from its cloud
/// tags, with missing values as `unknown`. MicroVM is not built yet.
fn enhanced_sets(
    workload: &Workload,
    cloud: &HashMap<String, String>,
) -> (HashMap<String, String>, HashMap<String, String>) {
    let value = |k: &str| match cloud.get(k).map(String::as_str) {
        None | Some("") => "unknown".to_string(),
        Some(v) => v.to_string(),
    };
    let (base, usage): (&[(&str, &str)], (&str, &str)) = match workload {
        Workload::ContainerApp { .. } => (
            &[
                ("name", "app_name"),
                ("origin", "origin"),
                ("region", "region"),
                ("resource_group", "resource_group"),
                ("revisionname", "revision"),
                ("subscription_id", "subscription_id"),
            ],
            ("replica", "replica_name"),
        ),
        Workload::CloudRun { .. } => (
            &[
                ("location", "location"),
                ("origin", "origin"),
                ("project_id", "project_id"),
                ("revision_name", "revision_name"),
                ("service_name", "service_name"),
            ],
            ("instance", "container_id"),
        ),
        Workload::CloudRunJob { .. } => (
            &[
                ("job_name", "job_name"),
                ("location", "location"),
                ("origin", "origin"),
                ("project_id", "project_id"),
            ],
            ("instance", "container_id"),
        ),
        Workload::AppService => (
            &[
                ("name", "app_name"),
                ("origin", "origin"),
                ("region", "region"),
                ("resource_group", "aas.resource.group"),
                ("subscription_id", "aas.subscription.id"),
            ],
            ("instance", "aas.environment.instance_name"),
        ),
        _ => return (HashMap::new(), HashMap::new()),
    };
    let base: HashMap<String, String> = base
        .iter()
        .map(|(tag, from)| (tag.to_string(), value(from)))
        .collect();
    let mut usage_set = base.clone();
    usage_set.insert(usage.0.to_string(), value(usage.1));
    (base, usage_set)
}

/// `env`, `service` and `version` from `DD_ENV`, `DD_SERVICE` and `DD_VERSION` when not empty,
/// lowercased.
fn unified_service_tags(get: impl Fn(&str) -> Option<String>) -> HashMap<String, String> {
    [
        ("env", "DD_ENV"),
        ("service", "DD_SERVICE"),
        ("version", "DD_VERSION"),
    ]
    .into_iter()
    .filter_map(|(tag, var)| {
        get(var)
            .filter(|v| !v.is_empty())
            .map(|v| (tag.to_string(), v.to_lowercase()))
    })
    .collect()
}

/// `DD_TAGS` then `DD_EXTRA_TAGS`, split on whitespace and commas. Each `key:value` is
/// lowercased; tags without a colon are dropped.
fn configured_tags(get: impl Fn(&str) -> Option<String>) -> HashMap<String, String> {
    ["DD_TAGS", "DD_EXTRA_TAGS"]
        .into_iter()
        .filter_map(get)
        .flat_map(|raw| {
            raw.split(|c: char| c.is_whitespace() || c == ',')
                .filter_map(|t| t.split_once(':'))
                .map(|(k, v)| (k.to_lowercase(), v.to_lowercase()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The workload's `origin` value. Go also uses it for `_dd.origin` on spans that have none.
pub fn origin(workload: &Workload) -> &'static str {
    match workload {
        Workload::MicroVm => "lambdamicrovm",
        Workload::CloudRun { .. } => "cloudrun",
        Workload::CloudRunJob { .. } => "cloudrunjobs",
        Workload::ContainerApp { .. } => "containerapp",
        Workload::AppService => "appservice",
        Workload::Local => "local",
    }
}

/// The workload's own tags. MicroVM is not built yet.
fn cloud_tags(
    workload: &Workload,
    get: impl Fn(&str) -> Option<String>,
) -> HashMap<String, String> {
    match workload {
        Workload::CloudRun { function, gcp } => cloud_run_tags(*function, gcp, get),
        Workload::CloudRunJob { gcp } => cloud_run_job_tags(gcp, get),
        Workload::ContainerApp { .. } => container_app_tags(get),
        Workload::AppService => app_service_tags(get),
        _ => HashMap::new(),
    }
}

/// Go's `AppService.GetTags`: `app_name`, `region` (even when empty), origin, and
/// `traceutil.GetAppServicesTags`. Only the Linux runtime lookup is built (datadog-init runs on
/// Linux), so the Windows extension-version tag is never added.
pub(crate) fn app_service_tags(get: impl Fn(&str) -> Option<String>) -> HashMap<String, String> {
    let var = |k: &str| get(k).unwrap_or_default();
    let or_unknown = |k: &str| get(k).unwrap_or_else(|| "unknown".to_string());
    let site = var("WEBSITE_SITE_NAME");
    let group = var("WEBSITE_RESOURCE_GROUP");
    // The part of WEBSITE_OWNER_NAME before `+`, only when there is a `+`.
    let subscription = var("WEBSITE_OWNER_NAME")
        .split_once('+')
        .map(|(s, _)| s.to_string())
        .unwrap_or_default();
    let resource_id = if subscription.is_empty() || group.is_empty() || site.is_empty() {
        String::new()
    } else {
        format!(
            "/subscriptions/{subscription}/resourcegroups/{group}/providers/microsoft.web/sites/{site}"
        )
    };
    let origin = origin(&Workload::AppService);
    let mut tags: HashMap<String, String> = [
        ("app_name", site.clone()),
        ("region", var("REGION_NAME")),
        ("origin", origin.to_string()),
        ("_dd.origin", origin.to_string()),
        (
            "aas.environment.instance_id",
            or_unknown("WEBSITE_INSTANCE_ID"),
        ),
        ("aas.environment.instance_name", or_unknown("COMPUTERNAME")),
        (
            "aas.environment.os",
            go_os(std::env::consts::OS).to_string(),
        ),
        ("aas.environment.runtime", linux_runtime(&get).to_string()),
        ("aas.resource.group", group),
        ("aas.resource.id", resource_id),
        ("aas.site.kind", "app".to_string()),
        ("aas.site.name", site),
        ("aas.site.type", "app".to_string()),
        ("aas.subscription.id", subscription),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    if let Some(runtime) = get("FUNCTIONS_WORKER_RUNTIME") {
        tags.insert("aas.environment.runtime".to_string(), runtime);
        tags.insert(
            "aas.environment.function_runtime".to_string(),
            var("FUNCTIONS_EXTENSION_VERSION"),
        );
        tags.insert("aas.site.kind".to_string(), "functionapp".to_string());
    }
    tags
}

/// Go's `runtime.GOOS` name for a Rust `std::env::consts::OS`.
fn go_os(os: &str) -> &str {
    match os {
        "macos" => "darwin",
        other => other,
    }
}

/// Go's `getLinuxRuntime`: the framework for `WEBSITE_STACK`.
fn linux_runtime(get: impl Fn(&str) -> Option<String>) -> &'static str {
    match get("WEBSITE_STACK").unwrap_or_default().as_str() {
        "DOCKER" => "Container",
        "" if get("DOCKER_SERVER_VERSION").is_some_and(|v| !v.is_empty()) => "Container",
        "NODE" => "Node.js",
        "PYTHON" => "Python",
        "JAVA" | "TOMCAT" => "Java",
        "DOTNETCORE" => ".NET",
        "PHP" => "PHP",
        _ => "unknown",
    }
}

/// Go's `CloudRun.GetTags`: the metadata values and the non-empty `K_*` values, each bare and
/// with the `gcr.` (service) or `gcrfx.` (gen 2 function) prefix, plus the resource name when
/// all of its parts are known.
pub(crate) fn cloud_run_tags(
    function: bool,
    gcp: &GcpMetadata,
    get: impl Fn(&str) -> Option<String>,
) -> HashMap<String, String> {
    let prefix = if function { "gcrfx." } else { "gcr." };
    let var = |k: &str| get(k).filter(|v| !v.is_empty());
    let origin = origin(&Workload::CloudRun {
        function,
        gcp: GcpMetadata::default(),
    });
    let mut tags: HashMap<String, String> = [
        ("origin".to_string(), origin.to_string()),
        ("_dd.origin".to_string(), origin.to_string()),
    ]
    .into_iter()
    .collect();
    let pairs = [
        ("container_id", gcp.container_id.clone()),
        ("location", gcp.location.clone()),
        ("project_id", gcp.project_id.clone()),
        ("revision_name", var("K_REVISION")),
        ("service_name", var("K_SERVICE")),
        ("configuration_name", var("K_CONFIGURATION")),
    ];
    for (key, value) in pairs {
        if let Some(v) = value {
            tags.insert(key.to_string(), v.clone());
            tags.insert(format!("{prefix}{key}"), v);
        }
    }
    let service_id = match (&gcp.project_id, &gcp.location, var("K_SERVICE")) {
        (Some(p), Some(l), Some(s)) => Some(format!("projects/{p}/locations/{l}/services/{s}")),
        _ => None,
    };
    if function {
        if let Some(target) = var("FUNCTION_TARGET") {
            tags.insert("gcrfx.build_function_target".to_string(), target);
        }
        if let Some(signature) = var("FUNCTION_SIGNATURE_TYPE") {
            tags.insert("gcrfx.function_signature_type".to_string(), signature);
        }
        if let (Some(id), Some(target)) = (service_id, var("FUNCTION_TARGET")) {
            tags.insert(
                "gcrfx.resource_name".to_string(),
                format!("{id}/functions/{target}"),
            );
        }
    } else if let Some(id) = service_id {
        tags.insert("gcr.resource_name".to_string(), id);
    }
    tags
}

/// Go's `CloudRunJobs.GetTags`: the metadata values bare and with the `gcrj.` prefix, the job
/// name bare and prefixed, the execution and task values prefixed only, each when not empty, and
/// the job's resource name when all of its parts are known.
pub(crate) fn cloud_run_job_tags(
    gcp: &GcpMetadata,
    get: impl Fn(&str) -> Option<String>,
) -> HashMap<String, String> {
    let var = |k: &str| get(k).filter(|v| !v.is_empty());
    let mut tags: HashMap<String, String> = [
        ("origin".to_string(), "cloudrunjobs".to_string()),
        ("_dd.origin".to_string(), "cloudrunjobs".to_string()),
    ]
    .into_iter()
    .collect();
    let bare_and_prefixed = [
        ("container_id", gcp.container_id.clone()),
        ("location", gcp.location.clone()),
        ("project_id", gcp.project_id.clone()),
        ("job_name", var("CLOUD_RUN_JOB")),
    ];
    for (key, value) in bare_and_prefixed {
        if let Some(v) = value {
            tags.insert(key.to_string(), v.clone());
            tags.insert(format!("gcrj.{key}"), v);
        }
    }
    let prefixed = [
        ("execution_name", "CLOUD_RUN_EXECUTION"),
        ("task_index", "CLOUD_RUN_TASK_INDEX"),
        ("task_attempt", "CLOUD_RUN_TASK_ATTEMPT"),
        ("task_count", "CLOUD_RUN_TASK_COUNT"),
    ];
    for (key, name) in prefixed {
        if let Some(v) = var(name) {
            tags.insert(format!("gcrj.{key}"), v);
        }
    }
    if let (Some(p), Some(l), Some(j)) = (&gcp.project_id, &gcp.location, var("CLOUD_RUN_JOB")) {
        tags.insert(
            "gcrj.resource_name".to_string(),
            format!("projects/{p}/locations/{l}/jobs/{j}"),
        );
    }
    tags
}

/// Go's `ContainerApp.GetTags`.
fn container_app_tags(get: impl Fn(&str) -> Option<String>) -> HashMap<String, String> {
    let var = |k: &str| get(k).unwrap_or_default();
    let app = var("CONTAINER_APP_NAME");
    let suffix = var("CONTAINER_APP_ENV_DNS_SUFFIX");
    let labels: Vec<&str> = suffix.split('.').collect();
    let region = match labels.len() {
        n if n >= 3 => labels[n - 3].to_string(),
        _ => "unknown".to_string(),
    };
    let subscription = var("DD_AZURE_SUBSCRIPTION_ID");
    let group = var("DD_AZURE_RESOURCE_GROUP");
    let origin = origin(&Workload::ContainerApp { name: app.clone() });

    let mut pairs = vec![
        ("app_name", app.clone()),
        ("aca.app.name", app.clone()),
        ("region", region.clone()),
        ("aca.app.region", region),
        ("revision", var("CONTAINER_APP_REVISION")),
        ("aca.app.revision", var("CONTAINER_APP_REVISION")),
        ("replica_name", var("CONTAINER_APP_REPLICA_NAME")),
        ("aca.replica.name", var("CONTAINER_APP_REPLICA_NAME")),
        ("origin", origin.to_string()),
        ("_dd.origin", origin.to_string()),
    ];
    if !subscription.is_empty() {
        pairs.push(("subscription_id", subscription.clone()));
        pairs.push(("aca.subscription.id", subscription.clone()));
    }
    if !group.is_empty() {
        pairs.push(("resource_group", group.clone()));
        pairs.push(("aca.resource.group", group.clone()));
    }
    if !subscription.is_empty() && !group.is_empty() && !app.is_empty() {
        let id = format!(
            "/subscriptions/{subscription}/resourcegroups/{group}/providers/microsoft.app/containerapps/{}",
            app.to_lowercase()
        );
        pairs.push(("resource_id", id.clone()));
        pairs.push(("aca.resource.id", id));
    }
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    type Env<'a> = &'a [(&'a str, &'a str)];

    fn lookup<'a>(vars: Env<'a>) -> impl Fn(&str) -> Option<String> + 'a {
        |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    fn sorted(m: HashMap<String, String>) -> BTreeMap<String, String> {
        m.into_iter().collect()
    }

    #[test]
    fn container_app_tags_cases() {
        for c in crate::cases::load("workloads.container-app-tags") {
            let got = sorted(container_app_tags(|k| c.input.env.get(k).cloned()));
            let want: BTreeMap<String, String> =
                serde_yaml::from_value(c.expected["tags"].clone()).unwrap();
            assert_eq!(got, want, "{}", c.name);
        }
    }

    #[test]
    fn cloud_run_tags() {
        let gcp = GcpMetadata {
            container_id: Some("id1".to_string()),
            location: Some("us-east1".to_string()),
            project_id: Some("proj".to_string()),
        };
        let vars: Env = &[
            ("K_SERVICE", "Svc"),
            ("K_REVISION", "Svc-01"),
            ("K_CONFIGURATION", ""),
            ("FUNCTION_TARGET", "handler"),
            ("FUNCTION_SIGNATURE_TYPE", "http"),
        ];
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let common = [
            ("origin", "cloudrun"),
            ("_dd.origin", "cloudrun"),
            ("container_id", "id1"),
            ("location", "us-east1"),
            ("project_id", "proj"),
            ("revision_name", "Svc-01"),
            ("service_name", "Svc"),
        ];
        // A service: gcr. copies and the service resource name; the empty K_CONFIGURATION is
        // left out and FUNCTION_* are ignored.
        let mut service = map(&common);
        service.extend(map(&[
            ("gcr.container_id", "id1"),
            ("gcr.location", "us-east1"),
            ("gcr.project_id", "proj"),
            ("gcr.revision_name", "Svc-01"),
            ("gcr.service_name", "Svc"),
            (
                "gcr.resource_name",
                "projects/proj/locations/us-east1/services/Svc",
            ),
        ]));
        assert_eq!(
            sorted(super::cloud_run_tags(false, &gcp, lookup(vars))),
            service
        );
        let mut function = map(&common);
        function.extend(map(&[
            ("gcrfx.container_id", "id1"),
            ("gcrfx.location", "us-east1"),
            ("gcrfx.project_id", "proj"),
            ("gcrfx.revision_name", "Svc-01"),
            ("gcrfx.service_name", "Svc"),
            ("gcrfx.build_function_target", "handler"),
            ("gcrfx.function_signature_type", "http"),
            (
                "gcrfx.resource_name",
                "projects/proj/locations/us-east1/services/Svc/functions/handler",
            ),
        ]));
        assert_eq!(
            sorted(super::cloud_run_tags(true, &gcp, lookup(vars))),
            function
        );
        // No metadata: no metadata tags and no resource name.
        let none = super::cloud_run_tags(false, &GcpMetadata::default(), lookup(vars));
        assert_eq!(
            sorted(none),
            map(&[
                ("origin", "cloudrun"),
                ("_dd.origin", "cloudrun"),
                ("revision_name", "Svc-01"),
                ("gcr.revision_name", "Svc-01"),
                ("service_name", "Svc"),
                ("gcr.service_name", "Svc"),
            ])
        );
    }

    #[test]
    fn cloud_run_job_tags() {
        let gcp = GcpMetadata {
            container_id: Some("id1".to_string()),
            location: Some("us-east1".to_string()),
            project_id: Some("proj".to_string()),
        };
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let all: Env = &[
            ("CLOUD_RUN_JOB", "Job"),
            ("CLOUD_RUN_EXECUTION", "Job-x1"),
            ("CLOUD_RUN_TASK_INDEX", "0"),
            ("CLOUD_RUN_TASK_ATTEMPT", ""),
            ("CLOUD_RUN_TASK_COUNT", "2"),
        ];
        let origin = [("origin", "cloudrunjobs"), ("_dd.origin", "cloudrunjobs")];
        let mut want = map(&origin);
        want.extend(map(&[
            ("container_id", "id1"),
            ("gcrj.container_id", "id1"),
            ("location", "us-east1"),
            ("gcrj.location", "us-east1"),
            ("project_id", "proj"),
            ("gcrj.project_id", "proj"),
            ("job_name", "Job"),
            ("gcrj.job_name", "Job"),
            ("gcrj.execution_name", "Job-x1"),
            ("gcrj.task_index", "0"),
            ("gcrj.task_count", "2"),
            (
                "gcrj.resource_name",
                "projects/proj/locations/us-east1/jobs/Job",
            ),
        ]));
        // (metadata, env) -> tags; the empty attempt is left out.
        let cases: [(&GcpMetadata, Env, BTreeMap<String, String>); 3] = [
            (&gcp, all, want),
            // An empty job name: no job tags and no resource name.
            (
                &gcp,
                &[("CLOUD_RUN_JOB", "")],
                map(&[
                    origin[0],
                    origin[1],
                    ("container_id", "id1"),
                    ("gcrj.container_id", "id1"),
                    ("location", "us-east1"),
                    ("gcrj.location", "us-east1"),
                    ("project_id", "proj"),
                    ("gcrj.project_id", "proj"),
                ]),
            ),
            // No metadata: no metadata tags and no resource name.
            (
                &GcpMetadata::default(),
                &[("CLOUD_RUN_JOB", "Job")],
                map(&[
                    origin[0],
                    origin[1],
                    ("job_name", "Job"),
                    ("gcrj.job_name", "Job"),
                ]),
            ),
        ];
        for (gcp, env, want) in cases {
            assert_eq!(
                sorted(super::cloud_run_job_tags(gcp, lookup(env))),
                want,
                "{env:?}"
            );
        }
    }

    #[test]
    fn app_service_tags_cases() {
        let map = |v: &serde_yaml::Value| -> BTreeMap<String, String> {
            serde_yaml::from_value(v.clone()).unwrap()
        };
        for c in crate::cases::load("workloads.app-service-tags") {
            let tags = app_service_tags(|k| c.input.env.get(k).cloned());
            let (enhanced, usage) = enhanced_sets(&Workload::AppService, &tags);
            let mut want = map(&c.expected["tags"]);
            // The case file is written for Linux.
            want.insert(
                "aas.environment.os".to_string(),
                go_os(std::env::consts::OS).to_string(),
            );
            assert_eq!(sorted(tags), want, "{} tags", c.name);
            assert_eq!(
                sorted(enhanced),
                map(&c.expected["enhanced"]),
                "{} enhanced",
                c.name
            );
            assert_eq!(sorted(usage), map(&c.expected["usage"]), "{} usage", c.name);
        }
    }

    #[test]
    fn trace_tags() {
        let aca = Workload::ContainerApp {
            name: "App".to_string(),
        };
        // (workload, sidecar, env) -> tags that must be present (key, value or None for absent)
        type Case<'a> = (
            &'a Workload,
            bool,
            Env<'a>,
            &'a [(&'a str, Option<&'a str>)],
        );
        let cases: [Case; 4] = [
            (
                &aca,
                false,
                &[
                    ("CONTAINER_APP_NAME", "App"),
                    ("DD_ENV", "Prod"),
                    ("DD_SERVICE", "Svc"),
                    ("DD_VERSION", ""),
                    ("DD_TAGS", "team:A env:from-tags,bad"),
                ],
                &[
                    ("env", Some("from-tags")),
                    ("service", Some("svc")),
                    ("version", None),
                    ("team", Some("a")),
                    ("bad", None),
                    ("app_name", Some("App")),
                    ("_dd.datadog_init_version", Some(VERSION)),
                    ("_dd.datadog_sidecar_version", None),
                ],
            ),
            (
                &aca,
                false,
                &[
                    ("CONTAINER_APP_NAME", "App"),
                    ("DD_TAGS", "origin:x a:1"),
                    ("DD_EXTRA_TAGS", "a:2"),
                ],
                &[("origin", Some("containerapp")), ("a", Some("2"))],
            ),
            (
                &Workload::Local,
                true,
                &[("DD_SERVICE", "S")],
                &[
                    ("service", Some("s")),
                    ("_dd.datadog_sidecar_version", Some(VERSION)),
                    ("_dd.datadog_init_version", None),
                    ("origin", None),
                ],
            ),
            (&Workload::Local, false, &[], &[("_dd.origin", None)]),
        ];
        for (w, sidecar, vars, want) in cases {
            let got = super::trace_tags(w, sidecar, lookup(vars));
            for (k, v) in want {
                assert_eq!(got.get(*k).map(String::as_str), *v, "{vars:?} {k}");
            }
        }
    }

    #[test]
    fn trace_agent_and_function_tags() {
        // (env) -> (_dd.compute_stats, function tags)
        type Case<'a> = (Env<'a>, Option<&'a str>, &'a [(&'a str, &'a str)]);
        let cases: [Case; 4] = [
            (&[], None, &[]),
            (
                &[("DD_SERVERLESS_INIT_ENABLE_BACKEND_TRACE_STATS", "true")],
                Some("1"),
                &[],
            ),
            (
                &[("DD_SERVERLESS_INIT_ENABLE_BACKEND_TRACE_STATS", "yes")],
                None,
                &[],
            ),
            (
                &[
                    ("DD_SERVERLESS_INIT_ENABLE_BACKEND_TRACE_STATS", "T"),
                    ("DD_ENV", "Prod"),
                    ("DD_TAGS", "Team:A"),
                    ("CONTAINER_APP_NAME", "App"),
                ],
                Some("1"),
                &[("env", "prod"), ("team", "a")],
            ),
        ];
        for (vars, compute_stats, function) in cases {
            let got = trace_agent_tags(HashMap::new(), lookup(vars));
            assert_eq!(
                got.get("_dd.compute_stats").map(String::as_str),
                compute_stats,
                "{vars:?}"
            );
            let want: BTreeMap<String, String> = function
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            assert_eq!(sorted(function_tags(lookup(vars))), want, "{vars:?}");
        }
    }

    #[test]
    fn metric_tags() {
        let vars: Env = &[
            ("CONTAINER_APP_NAME", "App"),
            ("CONTAINER_APP_REVISION", ""),
            ("CONTAINER_APP_REPLICA_NAME", "r1"),
            ("CONTAINER_APP_ENV_DNS_SUFFIX", "localhost"),
            ("DD_AZURE_RESOURCE_GROUP", "rg"),
            ("DD_ENV", "Prod"),
            ("DD_TAGS", "env:from-tags team:a"),
        ];
        let aca = Workload::ContainerApp {
            name: "App".to_string(),
        };
        let got = MetricTags::new(&aca, false, lookup(vars));
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let enhanced = [
            ("env", "from-tags"),
            ("team", "a"),
            ("name", "App"),
            ("origin", "containerapp"),
            ("region", "unknown"),
            ("resource_group", "rg"),
            ("revisionname", "unknown"),
            ("subscription_id", "unknown"),
            ("datadog_init_version", VERSION),
            ("sidecar", "false"),
        ];
        assert_eq!(sorted(got.enhanced), map(&enhanced));
        let usage = [
            ("env", "prod"),
            ("name", "App"),
            ("origin", "containerapp"),
            ("region", "unknown"),
            ("resource_group", "rg"),
            ("revisionname", "unknown"),
            ("subscription_id", "unknown"),
            ("replica", "r1"),
            ("datadog_init_version", VERSION),
            ("sidecar", "false"),
        ];
        assert_eq!(sorted(got.usage), map(&usage));
        let dogstatsd = [
            ("env", "from-tags"),
            ("team", "a"),
            ("app_name", "App"),
            ("aca.app.name", "App"),
            ("region", "unknown"),
            ("aca.app.region", "unknown"),
            ("revision", ""),
            ("aca.app.revision", ""),
            ("resource_group", "rg"),
            ("aca.resource.group", "rg"),
            ("origin", "containerapp"),
            ("_dd.origin", "containerapp"),
            ("_dd.datadog_init_version", VERSION),
        ];
        assert_eq!(sorted(got.dogstatsd), map(&dogstatsd));
    }
}
