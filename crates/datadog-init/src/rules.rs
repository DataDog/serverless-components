// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Global log processing rules (`DD_LOGS_CONFIG_PROCESSING_RULES`), like the Go Agent's
//! `ValidateProcessingRules` and `applyProcessingRules`.

use regex::Regex;
use serde::Deserialize;

#[derive(Deserialize)]
struct RawRule {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    pattern: String,
    #[serde(default)]
    replace_placeholder: String,
}

#[derive(Debug)]
enum Rule {
    Exclude(Regex),
    Include(Regex),
    Mask(Regex, String),
    /// `multi_line`, `exclude_truncated`, `remap_source`: nothing to do on stdout/stderr or
    /// files here (multi_line only earns the agent a warning).
    Ignored,
}

#[derive(Debug, Default)]
pub struct Rules(Vec<Rule>);

impl Rules {
    /// Parses the JSON list. Errors are Go's validation errors; Go then fails to start the
    /// logs agent.
    pub fn parse(json: Option<&str>) -> Result<Rules, String> {
        let Some(json) = json.filter(|j| !j.trim().is_empty()) else {
            return Ok(Rules::default());
        };
        let raw: Vec<RawRule> = serde_json::from_str(json).map_err(|e| e.to_string())?;
        raw.into_iter()
            .map(Rule::new)
            .collect::<Result<_, _>>()
            .map(Rules)
    }

    /// True when a `multi_line` rule is set: Go only warns about it.
    pub fn has_multi_line(json: Option<&str>) -> bool {
        json.and_then(|j| serde_json::from_str::<Vec<RawRule>>(j).ok())
            .is_some_and(|r| r.iter().any(|r| r.kind == "multi_line"))
    }

    /// Applies the rules in order. `None` when the log is dropped.
    pub fn apply(&self, mut content: String) -> Option<String> {
        for rule in &self.0 {
            match rule {
                Rule::Exclude(re) if re.is_match(&content) => return None,
                Rule::Include(re) if !re.is_match(&content) => return None,
                Rule::Mask(re, placeholder) => {
                    content = re.replace_all(&content, placeholder.as_str()).into_owned();
                }
                _ => {}
            }
        }
        Some(content)
    }
}

impl Rule {
    fn new(raw: RawRule) -> Result<Rule, String> {
        if raw.name.is_empty() {
            return Err("all processing rules must have a name".to_string());
        }
        let regex = || {
            if raw.pattern.is_empty() {
                return Err(format!(
                    "no pattern provided for processing rule: {}",
                    raw.name
                ));
            }
            Regex::new(&raw.pattern).map_err(|_| {
                format!(
                    "invalid pattern {} for processing rule: {}",
                    raw.pattern, raw.name
                )
            })
        };
        match raw.kind.as_str() {
            "exclude_at_match" => Ok(Rule::Exclude(regex()?)),
            "include_at_match" => Ok(Rule::Include(regex()?)),
            "mask_sequences" => Ok(Rule::Mask(regex()?, raw.replace_placeholder.clone())),
            "multi_line" => regex().map(|_| Rule::Ignored),
            "exclude_truncated" | "remap_source" => Ok(Rule::Ignored),
            "" => Err(format!(
                "type must be set for processing rule `{}`",
                raw.name
            )),
            other => Err(format!(
                "type {other} is not supported for processing rule `{}`",
                raw.name
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_rules_in_order() {
        let rules = r#"[
            {"type":"exclude_at_match","name":"drop","pattern":"drop-me"},
            {"type":"include_at_match","name":"keep","pattern":"^(out|secret)"},
            {"type":"mask_sequences","name":"mask","pattern":"secret-(\\d)\\d*","replace_placeholder":"[masked-$1]"},
            {"type":"multi_line","name":"ml","pattern":"\\d{4}"}
        ]"#;
        let rules = Rules::parse(Some(rules)).unwrap();
        let cases = [
            ("out-one", Some("out-one")),
            ("out drop-me", None),
            ("other line", None),
            (
                "out secret-1234 and secret-9",
                Some("out [masked-1] and [masked-9]"),
            ),
            ("", None),
        ];
        for (input, want) in cases {
            assert_eq!(rules.apply(input.to_string()).as_deref(), want, "{input:?}");
        }
    }

    #[test]
    fn rejects_rules_like_go() {
        let cases = [
            (
                r#"[{"type":"exclude_at_match","pattern":"x"}]"#,
                "all processing rules must have a name",
            ),
            (
                r#"[{"type":"mask_sequences","name":"m"}]"#,
                "no pattern provided for processing rule: m",
            ),
            (
                r#"[{"type":"include_at_match","name":"i","pattern":"("}]"#,
                "invalid pattern ( for processing rule: i",
            ),
            (
                r#"[{"name":"n","pattern":"x"}]"#,
                "type must be set for processing rule `n`",
            ),
            (
                r#"[{"type":"drop","name":"n","pattern":"x"}]"#,
                "type drop is not supported for processing rule `n`",
            ),
        ];
        for (json, want) in cases {
            assert_eq!(Rules::parse(Some(json)).unwrap_err(), want, "{json}");
        }
        assert!(Rules::parse(None).unwrap().apply("x".into()).is_some());
    }
}
