// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Reads the parity harness's shared test cases (`$PARITY_CASES_DIR/<id>.yaml`), written from
//! Go serverless-init's behavior. Returns no cases when the variable is unset.

use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Deserialize)]
pub struct File {
    pub cases: Vec<Case>,
}

#[derive(Deserialize)]
pub struct Case {
    pub name: String,
    pub input: Input,
    pub expected: BTreeMap<String, serde_yaml::Value>,
}

#[derive(Deserialize)]
pub struct Input {
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub meta: BTreeMap<String, String>,
    /// `logs.source`: the workload's default source.
    #[serde(default)]
    pub default: String,
}

pub fn load(id: &str) -> Vec<Case> {
    let Ok(dir) = std::env::var("PARITY_CASES_DIR") else {
        return Vec::new();
    };
    let path = std::path::Path::new(&dir).join(format!("{id}.yaml"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let file: File =
        serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(!file.cases.is_empty(), "{} has no cases", path.display());
    file.cases
}
