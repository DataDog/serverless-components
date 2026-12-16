// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Detects which cloud workload the agent runs in.

/// The cloud workload, detected from environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workload {
    ContainerApp { name: String },
    Local,
}

impl Workload {
    /// Detects the workload from a variable lookup.
    pub fn detect(get: impl Fn(&str) -> Option<String>) -> Workload {
        match get("CONTAINER_APP_NAME") {
            Some(name) if !name.is_empty() => Workload::ContainerApp { name },
            _ => Workload::Local,
        }
    }

    pub fn app_name(&self) -> Option<String> {
        match self {
            Workload::ContainerApp { name } => Some(name.clone()),
            Workload::Local => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect() {
        let cases: [(&[(&str, &str)], Workload); 3] = [
            (
                &[("CONTAINER_APP_NAME", "parity-app")],
                Workload::ContainerApp {
                    name: "parity-app".to_string(),
                },
            ),
            (&[("CONTAINER_APP_NAME", "")], Workload::Local),
            (&[], Workload::Local),
        ];
        for (vars, want) in cases {
            let got = Workload::detect(|k| {
                vars.iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| v.to_string())
            });
            assert_eq!(got, want, "vars {vars:?}");
        }
    }
}
