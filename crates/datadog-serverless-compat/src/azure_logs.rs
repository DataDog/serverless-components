// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Builds the fields that Azure Functions logs get.

use std::env;

use datadog_logs_agent::otlp::BaseFields;
use datadog_trace_agent::config;
use libdd_common::azure_app_services;

/// The log source for application logs depending on the app runtime
fn app_source(worker_runtime: &str) -> Option<&'static str> {
    match worker_runtime {
        "python" => Some("python"),
        "node" => Some("nodejs"),
        "java" => Some("java"),
        "dotnet-isolated" => Some("csharp"),
        _ => None,
    }
}

/// Builds the base fields that every Azure Functions log entry gets
fn azure_log_base_fields(
    aas_tags: &[(&str, &str)],
    env: impl Fn(&str) -> Option<String>,
) -> BaseFields {
    let non_empty = |name: &str| env(name).filter(|v| !v.is_empty());
    let service = non_empty("DD_SERVICE").or_else(|| non_empty("WEBSITE_SITE_NAME"));
    // DD_TAGS overrides the env, version and service tags. The other tags set here win over DD_TAGS.
    let dd_tags = non_empty("DD_TAGS").map(|tags| config::Tags::from_env_string(&tags));
    let dd_tag = |key: &str| {
        dd_tags
            .as_ref()
            .and_then(|tags| tags.tags().get(key).cloned())
    };

    let mut tags: Vec<String> = aas_tags
        .iter()
        .filter(|(_, value)| !value.is_empty() && *value != azure_app_services::UNKNOWN_VALUE)
        .map(|(key, value)| format!("{key}:{value}"))
        .collect();
    for (tag, value) in [
        ("env", dd_tag("env").or_else(|| non_empty("DD_ENV"))),
        (
            "version",
            dd_tag("version").or_else(|| non_empty("DD_VERSION")),
        ),
        ("service", dd_tag("service").or_else(|| service.clone())),
        ("region", non_empty(azure_app_services::REGION_NAME)),
        ("plan_tier", non_empty(azure_app_services::WEBSITE_SKU)),
        // TODO: add this to libdatadog's azure_app_services.rs and pull it from there
        ("slot_name", non_empty("WEBSITE_SLOT_NAME")),
        (
            "_dd.serverless_compat_version",
            non_empty("DD_SERVERLESS_COMPAT_VERSION"),
        ),
        ("_dd.origin", Some("azurefunction".to_string())),
    ] {
        if let Some(value) = value {
            tags.push(format!("{tag}:{value}"));
        }
    }
    if let Some(dd_tags) = &dd_tags {
        let mut extra: Vec<_> = dd_tags.tags().iter().collect();
        extra.sort();
        for (key, value) in extra {
            if !tags.iter().any(|t| t.split(':').next() == Some(key)) {
                tags.push(format!("{key}:{value}"))
            }
        }
    }

    BaseFields {
        service,
        hostname: Some(String::new()),
        source: Some("azurefunction".to_string()),
        app_source: non_empty("FUNCTIONS_WORKER_RUNTIME")
            .as_deref()
            .and_then(app_source)
            .map(String::from),
        tags: (!tags.is_empty()).then(|| tags.join(",")),
    }
}

pub(crate) fn azure_log_base_fields_from_env() -> BaseFields {
    let aas_tags: Vec<(&str, &str)> = azure_app_services::AAS_METADATA_FUNCTION
        .as_ref()
        .map(|metadata| metadata.get_function_tags().collect())
        .unwrap_or_default();

    azure_log_base_fields(&aas_tags, |name| env::var(name).ok())
}

#[cfg(test)]
mod azure_log_base_fields_tests {
    use super::{app_source, azure_log_base_fields};

    struct Case {
        name: &'static str,
        aas_tags: &'static [(&'static str, &'static str)],
        env: &'static [(&'static str, &'static str)],
        service: Option<&'static str>,
        app_source: Option<&'static str>,
        tags: Option<&'static str>,
    }

    #[test]
    fn test_app_source() {
        let cases = [
            ("python", Some("python")),
            ("node", Some("nodejs")),
            ("java", Some("java")),
            ("dotnet-isolated", Some("csharp")),
            ("powershell", None),
            ("", None),
        ];
        for (runtime, expected) in cases {
            assert_eq!(app_source(runtime), expected, "runtime {runtime:?}");
        }
    }

    #[test]
    fn test_azure_log_base_fields() {
        let cases = [
            Case {
                name: "everything set; unknown and empty aas values are dropped",
                aas_tags: &[
                    ("aas.resource.id", "/subscriptions/s/resourcegroups/rg"),
                    ("aas.site.name", "app"),
                    ("aas.site.type", "unknown"),
                    ("aas.site.kind", ""),
                ],
                env: &[
                    ("DD_SERVICE", "svc"),
                    ("WEBSITE_SITE_NAME", "site"),
                    ("DD_ENV", "prod"),
                    ("DD_VERSION", "1.2"),
                    ("DD_SERVERLESS_COMPAT_VERSION", "0.9"),
                    ("FUNCTIONS_WORKER_RUNTIME", "node"),
                    ("REGION_NAME", "eastus"),
                    ("WEBSITE_SKU", "ElasticPremium"),
                    ("WEBSITE_SLOT_NAME", "staging"),
                ],
                service: Some("svc"),
                app_source: Some("nodejs"),
                tags: Some(
                    "aas.resource.id:/subscriptions/s/resourcegroups/rg,aas.site.name:app,\
                     env:prod,version:1.2,service:svc,region:eastus,plan_tier:ElasticPremium,\
                     slot_name:staging,_dd.serverless_compat_version:0.9,_dd.origin:azurefunction",
                ),
            },
            Case {
                name: "service falls back to the site name; empty values are ignored",
                aas_tags: &[],
                env: &[
                    ("WEBSITE_SITE_NAME", "site"),
                    ("DD_ENV", ""),
                    ("REGION_NAME", ""),
                ],
                service: Some("site"),
                app_source: None,
                tags: Some("service:site,_dd.origin:azurefunction"),
            },
            Case {
                name: "DD_TAGS overrides env, version and service tags, the other base tags win, invalid entries are dropped",
                aas_tags: &[("aas.site.name", "app")],
                env: &[
                    ("DD_ENV", "prod"),
                    ("REGION_NAME", "eastus"),
                    (
                        "DD_TAGS",
                        "team:x env:dev version:9 service:svc2 region:other aas.site.name:other _dd.origin:other, alpha:y, bad:a:b nocolon",
                    ),
                ],
                service: None,
                app_source: None,
                tags: Some(
                    "aas.site.name:app,env:dev,version:9,service:svc2,region:eastus,\
                     _dd.origin:azurefunction,alpha:y,team:x",
                ),
            },
            Case {
                name: "nothing set, so only the origin tag",
                aas_tags: &[],
                env: &[],
                service: None,
                app_source: None,
                tags: Some("_dd.origin:azurefunction"),
            },
        ];
        for case in cases {
            let base = azure_log_base_fields(case.aas_tags, |key| {
                case.env
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            });
            assert_eq!(
                base.service.as_deref(),
                case.service,
                "{}: service",
                case.name
            );
            assert_eq!(
                base.app_source.as_deref(),
                case.app_source,
                "{}: app_source",
                case.name
            );
            assert_eq!(base.tags.as_deref(), case.tags, "{}: tags", case.name);
            assert_eq!(
                base.source.as_deref(),
                Some("azurefunction"),
                "{}: source",
                case.name
            );
        }
    }
}
