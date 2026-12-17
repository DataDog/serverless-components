// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Environment decisions: the defaults datadog-init sets for itself, and the tracer env it
//! gives the child. Each function takes a variable lookup and returns the vars to set.

/// Defaults set in datadog-init's own environment at start, so the agent config and the child
/// both see them. A var already set, even to "", is left alone. Sidecar mode also turns on logs
/// and non-local traffic. Go: `DetectMode` and `setEnvWithoutOverride`.
pub fn defaults(sidecar: bool, get: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let mut all = vec![
        ("DD_INSTRUMENTATION_TELEMETRY_ENABLED", "false"),
        ("DD_REMOTE_CONFIGURATION_ENABLED", "false"),
        ("DD_HOSTNAME", "none"),
        ("DD_APM_ENABLED", "true"),
        ("DD_TRACE_ENABLED", "true"),
    ];
    if sidecar {
        all.extend([
            ("DD_LOGS_ENABLED", "true"),
            ("DD_APM_NON_LOCAL_TRAFFIC", "true"),
            ("DD_DOGSTATSD_NON_LOCAL_TRAFFIC", "true"),
        ]);
    }
    all.into_iter()
        .filter(|(k, _)| get(k).is_none())
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The environment as it was when datadog-init started, before `defaults`. Go's agent config
/// reads the env once, at package init, so config-backed settings never see the mode defaults;
/// code that reads the env later (e.g. `DD_LOGS_ENABLED`) does. Seen on Go 1.13.0: a sidecar's
/// DogStatsD still listens on localhost only.
static AT_START: std::sync::OnceLock<std::collections::HashMap<String, String>> =
    std::sync::OnceLock::new();

/// Records the env for `at_start`. Call before setting `defaults`.
pub fn record_start() {
    let vars = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
    let _ = AT_START.set(vars.collect());
}

/// A variable as Go's agent config sees it: from the start env, empty meaning unset.
pub fn at_start(key: &str) -> Option<String> {
    AT_START.get()?.get(key).filter(|v| !v.is_empty()).cloned()
}

/// The tracer env for the child. The first of `/dd_tracer/{node,java,dotnet,python}/` that
/// `exists` picks the tracer. Node, Java and Python append to the current value (an empty one
/// counts as unset); .NET never overwrites a set var. Go: `autoInstrumentTracer`.
pub fn tracer_env(
    exists: impl Fn(&str) -> bool,
    get: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let append = |key: &str, sep: &str, token: &str| {
        let value = match get(key) {
            Some(cur) if !cur.is_empty() => format!("{cur}{sep}{token}"),
            _ => token.to_string(),
        };
        (key.to_string(), value)
    };
    if exists("/dd_tracer/node/") {
        vec![
            append(
                "NODE_PATH",
                ":",
                "/dd_tracer/node/:/dd_tracer/node/node_modules",
            ),
            append("NODE_OPTIONS", " ", "--require dd-trace/init"),
        ]
    } else if exists("/dd_tracer/java/") {
        vec![append(
            "JAVA_TOOL_OPTIONS",
            " ",
            "-javaagent:/dd_tracer/java/dd-java-agent.jar",
        )]
    } else if exists("/dd_tracer/dotnet/") {
        [
            ("CORECLR_ENABLE_PROFILING", "1"),
            ("CORECLR_PROFILER", "{846F5F1C-F9AE-4B07-969E-05C26BC060D8}"),
            (
                "CORECLR_PROFILER_PATH",
                "/dd_tracer/dotnet/Datadog.Trace.ClrProfiler.Native.so",
            ),
            ("DD_DOTNET_TRACER_HOME", "/dd_tracer/dotnet/"),
        ]
        .into_iter()
        .filter(|(k, _)| get(k).is_none())
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    } else if exists("/dd_tracer/python/") {
        vec![append("PYTHONPATH", ":", "/dd_tracer/python/")]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn lookup(env: &BTreeMap<String, String>) -> impl Fn(&str) -> Option<String> + '_ {
        |k| env.get(k).cloned()
    }

    fn cases<T: serde::de::DeserializeOwned>(id: &str) -> Option<Vec<T>> {
        #[derive(serde::Deserialize)]
        struct File<T> {
            cases: Vec<T>,
        }
        let Ok(dir) = std::env::var("PARITY_CASES_DIR") else {
            eprintln!("PARITY_CASES_DIR unset, skipping shared cases");
            return None;
        };
        let path = std::path::Path::new(&dir).join(format!("{id}.yaml"));
        let file: File<T> = serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(!file.cases.is_empty());
        Some(file.cases)
    }

    #[derive(serde::Deserialize)]
    struct Expected {
        set: BTreeMap<String, String>,
    }

    /// Runs the shared cases in `$PARITY_CASES_DIR/lifecycle.env-defaults.yaml`.
    #[test]
    fn defaults_match_go_cases() {
        #[derive(serde::Deserialize)]
        struct Case {
            name: String,
            input: Input,
            expected: Expected,
        }
        #[derive(serde::Deserialize)]
        struct Input {
            sidecar: bool,
            env: BTreeMap<String, String>,
        }
        for case in cases::<Case>("lifecycle.env-defaults").unwrap_or_default() {
            let got: BTreeMap<_, _> = defaults(case.input.sidecar, lookup(&case.input.env))
                .into_iter()
                .collect();
            assert_eq!(got, case.expected.set, "{}", case.name);
        }
    }

    /// Runs the shared cases in `$PARITY_CASES_DIR/lifecycle.tracer-auto-env.yaml`.
    #[test]
    fn tracer_env_matches_go_cases() {
        #[derive(serde::Deserialize)]
        struct Case {
            name: String,
            input: Input,
            expected: Expected,
        }
        #[derive(serde::Deserialize)]
        struct Input {
            dirs: Vec<String>,
            env: BTreeMap<String, String>,
        }
        for case in cases::<Case>("lifecycle.tracer-auto-env").unwrap_or_default() {
            let dirs = &case.input.dirs;
            let exists = |p: &str| dirs.iter().any(|d| p == format!("/dd_tracer/{d}/"));
            let got: BTreeMap<_, _> = tracer_env(exists, lookup(&case.input.env))
                .into_iter()
                .collect();
            assert_eq!(got, case.expected.set, "{}", case.name);
        }
    }

    /// Without the shared cases: one case per function.
    #[test]
    fn decisions() {
        let env = BTreeMap::from([("DD_HOSTNAME".to_string(), "h".to_string())]);
        let got: Vec<_> = defaults(false, lookup(&env))
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(
            got,
            [
                "DD_INSTRUMENTATION_TELEMETRY_ENABLED",
                "DD_REMOTE_CONFIGURATION_ENABLED",
                "DD_APM_ENABLED",
                "DD_TRACE_ENABLED"
            ]
        );
        let got = tracer_env(|p| p == "/dd_tracer/python/", |_| Some("/a".to_string()));
        assert_eq!(
            got,
            [(
                "PYTHONPATH".to_string(),
                "/a:/dd_tracer/python/".to_string()
            )]
        );
    }
}
