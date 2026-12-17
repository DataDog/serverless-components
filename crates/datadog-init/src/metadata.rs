// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The serverless-init metadata payload (Go's `comp/metadata/serverlessinit`): one `startup`
//! report of the workload's identity to `/api/v1/metadata`, when
//! `DD_SERVERLESS_INIT_METADATA_ENABLED` is true. Go waits for the identity (a non-empty
//! resource ID) and never sends without one. Container Apps and App Service report an identity
//! so far.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use datadog_fips::reqwest_adapter::create_reqwest_client_builder;
use serde_json::{Map, Value, json};
use tracing::{debug, warn};

use crate::metrics::{intake_url_prefix, parse_bool};
use crate::workload::Workload;

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_SITE: &str = "datadoghq.com";

/// Go's `CloudServiceMetadata`. Empty strings go out as `null`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Identity {
    pub workload_type: &'static str,
    pub resource_id: String,
    pub parent_resource_id: String,
    pub resource_name: String,
    pub region: String,
    pub azure_subscription_id: String,
    pub azure_resource_group: String,
    pub gcp_project_id: String,
    /// Raw runtime values in priority order, before the wrapped command's runtime.
    pub runtime_candidates: Vec<String>,
}

/// Go's `GetMetadata` for the workload, or `None` while the resource ID is empty (Go never
/// sends then) or for a workload not built yet.
pub fn identity(workload: &Workload, get: impl Fn(&str) -> Option<String>) -> Option<Identity> {
    let var = |k: &str| get(k).unwrap_or_default();
    let identity = match workload {
        Workload::ContainerApp { .. } => {
            let (sub, rg, app) = (
                var("DD_AZURE_SUBSCRIPTION_ID"),
                var("DD_AZURE_RESOURCE_GROUP"),
                var("CONTAINER_APP_NAME"),
            );
            let revision = var("CONTAINER_APP_REVISION");
            let parent = if sub.is_empty() || rg.is_empty() || app.is_empty() {
                String::new()
            } else {
                format!(
                    "/subscriptions/{sub}/resourcegroups/{rg}/providers/microsoft.app/containerapps/{app}"
                )
                .to_lowercase()
            };
            let resource = if parent.is_empty() || revision.is_empty() {
                String::new()
            } else {
                format!("{parent}/revisions/{revision}")
            };
            // Unlike the region tag, an unexpected DNS suffix gives no region, not `unknown`.
            let suffix = var("CONTAINER_APP_ENV_DNS_SUFFIX");
            let labels: Vec<&str> = suffix.split('.').collect();
            let region = match labels.len() {
                n if n >= 3 => labels[n - 3].to_string(),
                _ => String::new(),
            };
            Identity {
                workload_type: "azure_container_app",
                resource_id: resource,
                parent_resource_id: parent,
                resource_name: app,
                region,
                azure_subscription_id: sub,
                azure_resource_group: rg,
                ..Identity::default()
            }
        }
        // Go's `AppService.GetMetadata`: a web app's ARM ID is lowercased (payload only), a
        // function app's keeps its case. No parent.
        Workload::AppService => {
            let tags = crate::tags::app_service_tags(&get);
            let tag = |k: &str| tags.get(k).cloned().unwrap_or_default();
            let function_app = get("FUNCTIONS_WORKER_RUNTIME").is_some();
            let resource = tag("aas.resource.id");
            Identity {
                workload_type: if function_app {
                    "azure_function"
                } else {
                    "azure_app_service"
                },
                resource_id: if function_app {
                    resource
                } else {
                    resource.to_lowercase()
                },
                parent_resource_id: String::new(),
                resource_name: var("WEBSITE_SITE_NAME"),
                region: var("REGION_NAME"),
                azure_subscription_id: tag("aas.subscription.id"),
                azure_resource_group: tag("aas.resource.group"),
                gcp_project_id: String::new(),
                runtime_candidates: vec![
                    var("FUNCTIONS_WORKER_RUNTIME"),
                    stack_runtime(&var("WEBSITE_STACK")).to_string(),
                ],
            }
        }
        // Go's `CloudRun.GetMetadata`: the regional revision, with its service as the parent
        // (not a prefix of it). Every part must be known.
        Workload::CloudRun { function, gcp } => {
            let project = gcp.project_id.clone().unwrap_or_default();
            let region = gcp.location.clone().unwrap_or_default();
            let (service, revision) = (var("K_SERVICE"), var("K_REVISION"));
            let known = !project.is_empty() && !region.is_empty() && !service.is_empty();
            let base = format!("//run.googleapis.com/projects/{project}/locations/{region}");
            Identity {
                workload_type: if *function {
                    "cloud_run_function"
                } else {
                    "cloud_run_service"
                },
                resource_id: if known && !revision.is_empty() {
                    format!("{base}/revisions/{revision}")
                } else {
                    String::new()
                },
                parent_resource_id: if known {
                    format!("{base}/services/{service}")
                } else {
                    String::new()
                },
                resource_name: service,
                region,
                gcp_project_id: project,
                ..Identity::default()
            }
        }
        // Go's `CloudRunJobs.GetMetadata`: the regional execution, with its job as the parent
        // (not a prefix of it). The job must be known for both.
        Workload::CloudRunJob { gcp } => {
            let project = gcp.project_id.clone().unwrap_or_default();
            let region = gcp.location.clone().unwrap_or_default();
            let (job, execution) = (var("CLOUD_RUN_JOB"), var("CLOUD_RUN_EXECUTION"));
            let known = !project.is_empty() && !region.is_empty() && !job.is_empty();
            let base = format!("//run.googleapis.com/projects/{project}/locations/{region}");
            Identity {
                workload_type: "cloud_run_job",
                resource_id: if known && !execution.is_empty() {
                    format!("{base}/executions/{execution}")
                } else {
                    String::new()
                },
                parent_resource_id: if known {
                    format!("{base}/jobs/{job}")
                } else {
                    String::new()
                },
                resource_name: job,
                region,
                gcp_project_id: project,
                ..Identity::default()
            }
        }
        _ => return None,
    };
    (!identity.resource_id.trim().is_empty()).then_some(identity)
}

/// Go's `appServiceStackRuntime`: DOCKER, SITECONTAINERS and other stacks name no runtime.
fn stack_runtime(stack: &str) -> &'static str {
    match stack {
        "NODE" => "Node.js",
        "PYTHON" => "Python",
        "JAVA" | "TOMCAT" => "Java",
        "DOTNETCORE" => ".NET",
        "PHP" => "PHP",
        "RUBY" => "Ruby",
        _ => "",
    }
}

/// Go's `resolveRuntime`: the override, then the workload's candidates, then the runtime of
/// the wrapped command; the first that isn't empty, `unknown`, `container` or `null`.
pub fn resolve_runtime(override_: &str, candidates: &[String], command: &[String]) -> String {
    std::iter::once(override_.to_string())
        .chain(candidates.iter().cloned())
        .chain(std::iter::once(command_runtime(command).to_string()))
        .map(|c| c.trim().to_string())
        .find(|c| {
            !matches!(
                c.to_lowercase().as_str(),
                "" | "unknown" | "container" | "null"
            )
        })
        .unwrap_or_default()
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn command_runtime(command: &[String]) -> &'static str {
    let Some(first) = command.first() else {
        return "";
    };
    match base(first) {
        "ddtrace-run" if command.len() > 1 && executable_runtime(&command[1]) == "Python" => {
            return "Python";
        }
        "bundle"
            if command.len() > 2
                && command[1] == "exec"
                && executable_runtime(&command[2]) == "Ruby" =>
        {
            return "Ruby";
        }
        _ => {}
    }
    executable_runtime(first)
}

fn executable_runtime(executable: &str) -> &'static str {
    let name = base(executable);
    match name {
        "node" | "nodejs" | "npm" => "Node.js",
        "java" => "Java",
        "dotnet" => ".NET",
        "php" => "PHP",
        "ruby" | "rails" | "rake" | "puma" | "sidekiq" => "Ruby",
        "gunicorn" | "uvicorn" | "flask" | "celery" => "Python",
        _ if is_python(name) => "Python",
        _ => "",
    }
}

/// `^python([0-9]+(\.[0-9]+)*)?$`
fn is_python(name: &str) -> bool {
    let Some(version) = name.strip_prefix("python") else {
        return false;
    };
    version.is_empty()
        || version
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Go's `buildFields` merged over `agentmetadata.Data.Init`, with `report_reason`.
/// `tags` is the merged tag map (USTs, `DD_TAGS`, cloud tags) that gives `dd_env` and friends.
/// `wrapped_command` is always `null`: the opt-in scrubbed form is not built.
pub fn fields(
    identity: &Identity,
    tags: &HashMap<String, String>,
    sidecar: bool,
    command: &[String],
    startup_time_ms: i64,
    get: impl Fn(&str) -> Option<String>,
) -> Map<String, Value> {
    let command: &[String] = if sidecar { &[] } else { command };
    let tag = |k: &str| tags.get(k).cloned().unwrap_or_default();
    let site = get("DD_SITE")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_SITE.to_string());
    let runtime = resolve_runtime(
        &get("DD_SERVERLESS_METADATA_RUNTIME").unwrap_or_default(),
        &identity.runtime_candidates,
        command,
    );
    let agent_version = env!("CARGO_PKG_VERSION");
    let strings = [
        ("install_method_tool", "undefined".to_string()),
        ("agent_version", agent_version.to_string()),
        ("agent_version_base", agent_version.to_string()),
        ("agent_commit", String::new()),
        ("flavor", "serverless-init".to_string()),
        ("infrastructure_mode", "full".to_string()),
        ("serverless_init_version", crate::tags::VERSION.to_string()),
        ("resource_id", identity.resource_id.clone()),
        ("resource_name", identity.resource_name.clone()),
        ("workload_type", identity.workload_type.to_string()),
        ("parent_resource_id", identity.parent_resource_id.clone()),
        ("region", identity.region.clone()),
        ("gcp_project_id", identity.gcp_project_id.clone()),
        ("aws_account_id", String::new()),
        (
            "azure_subscription_id",
            identity.azure_subscription_id.clone(),
        ),
        (
            "azure_resource_group",
            identity.azure_resource_group.clone(),
        ),
        (
            "deployment_model",
            if sidecar { "sidecar" } else { "in-container" }.to_string(),
        ),
        ("runtime", runtime),
        ("dd_env", tag("env")),
        ("dd_site", site),
        ("dd_version", tag("version")),
        ("dd_service", tag("service")),
        ("report_reason", "startup".to_string()),
    ];
    let mut out: Map<String, Value> = strings
        .into_iter()
        .map(|(k, v)| {
            let v = if v.is_empty() {
                Value::Null
            } else {
                Value::String(v)
            };
            (k.to_string(), v)
        })
        .collect();
    // agentmetadata.Data.Init sets these; buildFields doesn't null them.
    for k in [
        "install_method_tool_version",
        "install_method_installer_version",
        "package_version",
    ] {
        out.insert(k.to_string(), Value::String(String::new()));
    }
    out.insert("agent_startup_time_ms".to_string(), json!(startup_time_ms));
    out.insert("wrapped_command".to_string(), Value::Null);
    out
}

pub fn enabled(get: impl Fn(&str) -> Option<String>) -> bool {
    parse_bool(get("DD_SERVERLESS_INIT_METADATA_ENABLED").as_deref())
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// Sends the startup payload in the background, like Go's first inventory run.
pub fn start(
    api_key: &str,
    workload: &Workload,
    tags: &HashMap<String, String>,
    args: &[String],
    get: impl Fn(&str) -> Option<String>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !enabled(&get) {
        return None;
    }
    let identity = identity(workload, &get)?;
    let fields = fields(
        &identity,
        tags,
        args.is_empty(),
        args,
        now_ns() / 1_000_000,
        &get,
    );
    let body = json!({
        "hostname": "",
        "timestamp": now_ns(),
        "agent_metadata": fields,
        "uuid": uuid::Uuid::new_v4().to_string(),
    });
    let url = match intake_url_prefix(&get) {
        Ok(prefix) => format!("{prefix}/api/v1/metadata"),
        Err(e) => {
            warn!("datadog-init: metadata not sent: {e}");
            return None;
        }
    };
    let mut client = match create_reqwest_client_builder() {
        Ok(c) => c.timeout(HTTP_TIMEOUT),
        Err(e) => {
            warn!("datadog-init: metadata not sent: {e}");
            return None;
        }
    };
    client = match crate::proxy::apply(client, &get) {
        Ok(c) => c,
        Err(e) => {
            warn!("datadog-init: metadata not sent: {e}");
            return None;
        }
    };
    let client = match client.build() {
        Ok(c) => c,
        Err(e) => {
            warn!("datadog-init: metadata not sent: {e}");
            return None;
        }
    };
    let api_key = api_key.to_string();
    Some(tokio::spawn(async move {
        match client
            .post(&url)
            .header("DD-API-KEY", api_key)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
        {
            Ok(r) => debug!("datadog-init: metadata sent ({})", r.status()),
            Err(e) => warn!("datadog-init: metadata not sent: {e}"),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    const APP: &str =
        "/subscriptions/sub/resourcegroups/rg/providers/microsoft.app/containerapps/my-app";

    #[test]
    fn container_app_identity() {
        let full = [
            ("CONTAINER_APP_NAME", "My-App"),
            ("CONTAINER_APP_REVISION", "My-App--01"),
            ("DD_AZURE_SUBSCRIPTION_ID", "SUB"),
            ("DD_AZURE_RESOURCE_GROUP", "RG"),
            (
                "CONTAINER_APP_ENV_DNS_SUFFIX",
                "env.eastus.azurecontainerapps.io",
            ),
        ];
        let without = |drop: &str| -> Vec<(&str, &str)> {
            full.iter().copied().filter(|(k, _)| *k != drop).collect()
        };
        let with = |k: &'static str, v: &'static str| -> Vec<(&str, &str)> {
            let mut vars = without(k);
            vars.push((k, v));
            vars
        };
        type Case<'a> = (&'a str, Vec<(&'a str, &'a str)>, Option<(&'a str, &'a str)>);
        let cases: Vec<Case> = vec![
            // The parent ARM ID is lowercased whole; the revision keeps its case.
            ("all set", full.to_vec(), Some((APP, "eastus"))),
            (
                "no revision: no identity",
                without("CONTAINER_APP_REVISION"),
                None,
            ),
            (
                "empty subscription: no identity",
                with("DD_AZURE_SUBSCRIPTION_ID", ""),
                None,
            ),
            (
                "short DNS suffix: no region",
                with("CONTAINER_APP_ENV_DNS_SUFFIX", "localhost"),
                Some((APP, "")),
            ),
        ];
        for (name, vars, want) in cases {
            let get = lookup(&vars);
            let workload = Workload::detect(&get);
            let got = identity(&workload, &get);
            match want {
                None => assert_eq!(got, None, "{name}"),
                Some((parent, region)) => {
                    let got = got.unwrap_or_else(|| panic!("{name}: no identity"));
                    assert_eq!(got.workload_type, "azure_container_app", "{name}");
                    assert_eq!(got.parent_resource_id, parent, "{name}");
                    assert_eq!(
                        got.resource_id,
                        format!("{parent}/revisions/My-App--01"),
                        "{name}"
                    );
                    assert_eq!(got.resource_name, "My-App", "{name}");
                    assert_eq!(got.region, region, "{name}");
                    assert_eq!(got.azure_subscription_id, "SUB", "{name}");
                    assert_eq!(got.azure_resource_group, "RG", "{name}");
                }
            }
        }
        assert_eq!(identity(&Workload::Local, lookup(&full)), None);
    }

    #[test]
    fn cloud_run_identity() {
        use crate::gcp::GcpMetadata;
        let known = GcpMetadata {
            container_id: None,
            location: Some("us-east1".to_string()),
            project_id: Some("proj".to_string()),
        };
        let vars = [("K_SERVICE", "Svc"), ("K_REVISION", "Svc-01")];
        let base = "//run.googleapis.com/projects/proj/locations/us-east1";
        // (function, metadata, env) -> (type, resource ID, parent) or None for no identity
        type Case<'a> = (
            bool,
            &'a GcpMetadata,
            &'a [(&'a str, &'a str)],
            Option<(&'a str, String, String)>,
        );
        let cases: [Case; 4] = [
            (
                false,
                &known,
                &vars,
                Some((
                    "cloud_run_service",
                    format!("{base}/revisions/Svc-01"),
                    format!("{base}/services/Svc"),
                )),
            ),
            (
                true,
                &known,
                &vars,
                Some((
                    "cloud_run_function",
                    format!("{base}/revisions/Svc-01"),
                    format!("{base}/services/Svc"),
                )),
            ),
            (false, &known, &[("K_SERVICE", "Svc")], None),
            (false, &GcpMetadata::default(), &vars, None),
        ];
        for (function, gcp, env, want) in cases {
            let w = Workload::CloudRun {
                function,
                gcp: gcp.clone(),
            };
            let got = identity(&w, lookup(env)).map(|i| {
                assert_eq!(
                    (i.resource_name.as_str(), i.region.as_str()),
                    ("Svc", "us-east1")
                );
                assert_eq!(i.gcp_project_id, "proj");
                (i.workload_type, i.resource_id, i.parent_resource_id)
            });
            assert_eq!(got, want, "{function} {gcp:?} {env:?}");
        }
    }

    #[test]
    fn cloud_run_job_identity() {
        use crate::gcp::GcpMetadata;
        let known = GcpMetadata {
            container_id: None,
            location: Some("us-east1".to_string()),
            project_id: Some("proj".to_string()),
        };
        let base = "//run.googleapis.com/projects/proj/locations/us-east1";
        let full = [("CLOUD_RUN_JOB", "Job"), ("CLOUD_RUN_EXECUTION", "Job-x1")];
        // (metadata, env) -> (resource ID, parent) or None for no identity
        type Case<'a> = (
            &'a GcpMetadata,
            &'a [(&'a str, &'a str)],
            Option<(String, String)>,
        );
        let cases: [Case; 4] = [
            (
                &known,
                &full,
                Some((
                    format!("{base}/executions/Job-x1"),
                    format!("{base}/jobs/Job"),
                )),
            ),
            (&known, &[("CLOUD_RUN_JOB", "Job")], None),
            (&known, &[("CLOUD_RUN_EXECUTION", "Job-x1")], None),
            (&GcpMetadata::default(), &full, None),
        ];
        for (gcp, env, want) in cases {
            let w = Workload::CloudRunJob { gcp: gcp.clone() };
            let got = identity(&w, lookup(env)).map(|i| {
                assert_eq!(
                    (i.workload_type, i.resource_name.as_str(), i.region.as_str()),
                    ("cloud_run_job", "Job", "us-east1")
                );
                assert_eq!(i.gcp_project_id, "proj");
                (i.resource_id, i.parent_resource_id)
            });
            assert_eq!(got, want, "{gcp:?} {env:?}");
        }
    }

    #[test]
    fn app_service_identity() {
        const ID: &str =
            "/subscriptions/Sub/resourcegroups/RG/providers/microsoft.web/sites/My-Site";
        let base = [
            ("WEBSITE_STACK", "NODE"),
            ("WEBSITE_SITE_NAME", "My-Site"),
            ("REGION_NAME", "East US"),
            ("WEBSITE_OWNER_NAME", "Sub+RG-EastUSwebspace"),
            ("WEBSITE_RESOURCE_GROUP", "RG"),
        ];
        // (name, extra env, workload type, resource ID or None for no identity, runtime)
        type Case<'a> = (
            &'a str,
            &'a [(&'a str, &'a str)],
            &'a str,
            Option<String>,
            &'a str,
        );
        let cases: [Case; 4] = [
            (
                "web app: lowercased ARM ID, runtime from the stack",
                &[],
                "azure_app_service",
                Some(ID.to_lowercase()),
                "Node.js",
            ),
            (
                "function app: ARM ID keeps its case, worker runtime first",
                &[("FUNCTIONS_WORKER_RUNTIME", "dotnet-isolated")],
                "azure_function",
                Some(ID.to_string()),
                "dotnet-isolated",
            ),
            (
                "DOCKER stack names no runtime",
                &[("WEBSITE_STACK", "DOCKER")],
                "azure_app_service",
                Some(ID.to_lowercase()),
                "",
            ),
            (
                "owner without +: no resource ID, no identity",
                &[("WEBSITE_OWNER_NAME", "Sub")],
                "",
                None,
                "",
            ),
        ];
        for (name, extra, workload_type, resource, runtime) in cases {
            let mut vars: Vec<(&str, &str)> = base.to_vec();
            vars.retain(|(k, _)| !extra.iter().any(|(e, _)| e == k));
            vars.extend_from_slice(extra);
            let get = lookup(&vars);
            let got = identity(&Workload::detect(&get), &get);
            let Some(resource) = resource else {
                assert_eq!(got, None, "{name}");
                continue;
            };
            let got = got.unwrap_or_else(|| panic!("{name}: no identity"));
            assert_eq!(got.workload_type, workload_type, "{name}");
            assert_eq!(got.resource_id, resource, "{name}");
            assert_eq!(got.parent_resource_id, "", "{name}");
            assert_eq!(got.region, "East US", "{name}");
            assert_eq!(got.azure_subscription_id, "Sub", "{name}");
            assert_eq!(got.azure_resource_group, "RG", "{name}");
            let f = fields(&got, &HashMap::new(), true, &[], 0, &get);
            let want = if runtime.is_empty() {
                Value::Null
            } else {
                Value::String(runtime.to_string())
            };
            assert_eq!(f["runtime"], want, "{name}");
        }
    }

    #[test]
    fn runtime_resolution() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let cases: [(&str, &[&str], &[&str], &str); 12] = [
            ("", &[], &[], ""),
            ("", &[], &["/parity-app"], ""),
            ("", &[], &["/usr/bin/node", "app.js"], "Node.js"),
            ("", &[], &["python3.12", "app.py"], "Python"),
            ("", &[], &["python3."], ""),
            ("", &[], &["ddtrace-run", "python", "app.py"], "Python"),
            ("", &[], &["ddtrace-run", "node"], ""),
            ("", &[], &["bundle", "exec", "puma"], "Ruby"),
            (" Go ", &[], &["node"], "Go"),
            (
                "unknown",
                &["container", "dotnet-isolated"],
                &["node"],
                "dotnet-isolated",
            ),
            ("NULL", &[], &["java", "-jar"], "Java"),
            ("", &[], &["gunicorn"], "Python"),
        ];
        for (over, candidates, command, want) in cases {
            assert_eq!(
                resolve_runtime(over, &s(candidates), &s(command)),
                want,
                "{over:?} {candidates:?} {command:?}"
            );
        }
    }

    #[test]
    fn fields_null_empty_values() {
        let id = Identity {
            workload_type: "azure_container_app",
            resource_id: "r".into(),
            ..Default::default()
        };
        let tags = HashMap::from([("env".to_string(), "prod".to_string())]);
        let cmd = vec!["node".to_string()];
        let f = fields(&id, &tags, false, &cmd, 5, lookup(&[]));
        assert_eq!(f["dd_env"], "prod");
        assert_eq!(f["dd_service"], Value::Null);
        assert_eq!(f["region"], Value::Null);
        assert_eq!(f["dd_site"], "datadoghq.com");
        assert_eq!(f["deployment_model"], "in-container");
        assert_eq!(f["runtime"], "Node.js");
        assert_eq!(f["report_reason"], "startup");
        assert_eq!(f["package_version"], "");
        // A sidecar has no wrapped command.
        let f = fields(&id, &tags, true, &cmd, 5, lookup(&[]));
        assert_eq!(f["deployment_model"], "sidecar");
        assert_eq!(f["runtime"], Value::Null);
    }

    #[test]
    fn gate_follows_parse_bool() {
        for (value, want) in [
            (None, false),
            (Some("true"), true),
            (Some("1"), true),
            (Some("yes"), false),
        ] {
            let vars: Vec<(&str, &str)> = value
                .map(|v| vec![("DD_SERVERLESS_INIT_METADATA_ENABLED", v)])
                .unwrap_or_default();
            assert_eq!(enabled(lookup(&vars)), want, "{value:?}");
        }
    }
}
