// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The Go Agent's metric-name rules: a namespace added to names (except names starting with an
//! excluded prefix), then a filter list that drops names, compared as the intake stores them.
//! Ported from the Go Agent's `enrich.go` (`isExcluded`) and `pkg/metrics/metricname`.

/// The Go Agent's default `statsd_metric_namespace_blacklist`.
pub const DEFAULT_NAMESPACE_EXCLUSIONS: &[&str] = &[
    "datadog.agent",
    "datadog.dogstatsd",
    "datadog.process",
    "datadog.trace_agent",
    "datadog.tracer",
    "activemq",
    "activemq_58",
    "airflow",
    "cassandra",
    "confluent",
    "hazelcast",
    "hive",
    "ignite",
    "jboss",
    "jvm",
    "kafka",
    "presto",
    "sidekiq",
    "solr",
    "tomcat",
    "runtime",
];

/// The longest metric name the intake stores.
const MAX_LENGTH: usize = 350;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricNameRules {
    /// Empty, or ends with a dot.
    namespace: String,
    namespace_exclusions: Vec<String>,
    /// Normalized filter list entries: whole names, or prefixes with `match_prefix`.
    filter: Vec<String>,
    match_prefix: bool,
    /// Normalized `metric_filterlist_prefix` prefixes.
    rule_prefixes: Vec<String>,
    /// Exceptions pooled from every rule, as Go does: normalized prefixes and whole names.
    except_prefix: Vec<String>,
    except_exact: Vec<String>,
}

/// One `metric_filterlist_prefix` entry: names starting with `prefix` are dropped, except
/// those starting with an `except_prefix` entry or equal to an `except_exact` entry. A missing
/// `prefix` is empty and matches every name.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct PrefixRule {
    pub prefix: String,
    pub except_prefix: Vec<String>,
    pub except_exact: Vec<String>,
}

impl MetricNameRules {
    /// A dot is added to a namespace that lacks one. Filter entries that no stored name can
    /// match are dropped, as Go does.
    pub fn new(
        namespace: &str,
        namespace_exclusions: Vec<String>,
        filter: &[String],
        match_prefix: bool,
    ) -> Self {
        let mut namespace = namespace.to_string();
        if !namespace.is_empty() && !namespace.ends_with('.') {
            namespace.push('.');
        }
        let filter = filter
            .iter()
            .filter_map(|e| {
                if match_prefix {
                    normalize_prefix(e)
                } else {
                    normalize(e)
                }
            })
            .collect();
        MetricNameRules {
            namespace,
            namespace_exclusions,
            filter,
            match_prefix,
            ..Default::default()
        }
    }

    /// Adds `metric_filterlist_prefix` rules. Entries that no stored name can match are
    /// dropped, as Go's `NormalizePrefixRules` does.
    #[must_use]
    pub fn with_prefix_rules(mut self, rules: &[PrefixRule]) -> Self {
        for rule in rules {
            let Some(prefix) = normalize_prefix(&rule.prefix) else {
                continue;
            };
            self.rule_prefixes.push(prefix);
            self.except_exact
                .extend(rule.except_exact.iter().filter_map(|e| normalize(e)));
            self.except_prefix.extend(
                rule.except_prefix
                    .iter()
                    .filter_map(|e| normalize_prefix(e)),
            );
        }
        self
    }

    /// The name to send, or `None` when the filter list drops it.
    pub fn apply(&self, name: &str) -> Option<String> {
        let name = if !self.namespace.is_empty()
            && !self
                .namespace_exclusions
                .iter()
                .any(|p| name.starts_with(p.as_str()))
        {
            format!("{}{}", self.namespace, name)
        } else {
            name.to_string()
        };
        if self.filtered(&name) {
            None
        } else {
            Some(name)
        }
    }

    fn filtered(&self, name: &str) -> bool {
        if self.filter.is_empty() && self.rule_prefixes.is_empty() {
            return false;
        }
        let Some(key) = normalize(name) else {
            return false;
        };
        let starts = |list: &[String]| list.iter().any(|p| key.starts_with(p.as_str()));
        let listed = if self.match_prefix {
            starts(&self.filter)
        } else {
            self.filter.contains(&key)
        };
        listed
            || (starts(&self.rule_prefixes)
                && !starts(&self.except_prefix)
                && !self.except_exact.contains(&key))
    }
}

/// The metric name as the intake stores it, or `None` when the intake rejects it (empty, too
/// long, or no ASCII letter). Go: `metricname.NormalizeAppend`.
pub fn normalize(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_LENGTH {
        return None;
    }
    let start = bytes.iter().position(u8::is_ascii_alphabetic)?;
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len() - start);
    for &c in &bytes[start..] {
        // The first byte is a letter, so `out` is never empty below.
        let last = out.last().copied().unwrap_or(b'a');
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if c == b'.' {
            if last == b'_' {
                out.pop();
            }
            out.push(b'.');
        } else if last != b'.' && last != b'_' {
            out.push(b'_');
        }
    }
    if out.last() == Some(&b'_') {
        out.pop();
    }
    // Only ASCII bytes are pushed.
    String::from_utf8(out).ok()
}

/// Like `normalize`, but keeps the boundary underscore a trailing separator would get, and the
/// empty prefix matches everything. Go: `metricname.NormalizePrefixAppend`.
fn normalize_prefix(prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        return Some(String::new());
    }
    let mut out = normalize(prefix)?;
    let last = prefix.as_bytes()[prefix.len() - 1];
    if !last.is_ascii_alphanumeric() && last != b'.' && !out.ends_with('.') {
        out.push('_');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_follows_go() {
        let cases = [
            ("a.b_c", Some("a.b_c")),
            ("1abc", Some("abc")),
            ("a__b", Some("a_b")),
            ("a_.b", Some("a.b")),
            ("a._b", Some("a.b")),
            ("a-b!", Some("a_b")),
            ("a..b.", Some("a..b.")),
            ("héllo", Some("h_llo")),
            ("", None),
            ("123", None),
        ];
        for (name, want) in cases {
            assert_eq!(normalize(name).as_deref(), want, "{name}");
        }
        let prefixes = [
            ("", Some("")),
            ("service_", Some("service_")),
            ("service.", Some("service.")),
            ("a.-", Some("a.")),
            ("123.", None),
        ];
        for (prefix, want) in prefixes {
            assert_eq!(normalize_prefix(prefix).as_deref(), want, "{prefix}");
        }
    }

    #[test]
    fn prefix_rules_follow_go() {
        let rule = |prefix: &str, except_prefix: &[&str], except_exact: &[&str]| PrefixRule {
            prefix: prefix.to_string(),
            except_prefix: except_prefix.iter().map(|s| s.to_string()).collect(),
            except_exact: except_exact.iter().map(|s| s.to_string()).collect(),
        };
        let rules = [
            rule("a.", &["a.keep"], &["a.exact"]),
            // Exceptions apply to every rule, but a dropped rule's exceptions go with it.
            rule("b.", &["b.a"], &[]),
            rule("123.", &["b.kept"], &[]),
        ];
        let names = MetricNameRules::new("", vec![], &[], false).with_prefix_rules(&rules);
        // (name, dropped)
        let cases = [
            ("a.x", true),
            ("a.keep.x", false),
            ("a.exact", false),
            ("a.exact.x", true),
            ("a-x", false),
            ("b.x", true),
            ("b.a.x", false),
            ("a.b.a", true),
            ("b.kept", true),
            ("c.x", false),
        ];
        for (name, dropped) in cases {
            assert_eq!(names.apply(name).is_none(), dropped, "{name}");
        }
        let all =
            MetricNameRules::new("", vec![], &[], false).with_prefix_rules(&[rule("", &[], &[])]);
        assert_eq!(all.apply("x"), None);
    }

    #[test]
    fn apply_follows_go() {
        let defaults: Vec<String> = DEFAULT_NAMESPACE_EXCLUSIONS
            .iter()
            .map(|s| s.to_string())
            .collect();
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // (namespace, exclusions, filter, match_prefix, name, want)
        type Case<'a> = (
            &'a str,
            Vec<String>,
            Vec<String>,
            bool,
            &'a str,
            Option<&'a str>,
        );
        let cases: Vec<Case> = vec![
            ("", defaults.clone(), vec![], false, "a.b", Some("a.b")),
            ("ns", defaults.clone(), vec![], false, "a.b", Some("ns.a.b")),
            (
                "ns.",
                defaults.clone(),
                vec![],
                false,
                "a.b",
                Some("ns.a.b"),
            ),
            (
                "ns",
                defaults.clone(),
                vec![],
                false,
                "jvm.heap",
                Some("jvm.heap"),
            ),
            (
                "ns",
                defaults.clone(),
                vec![],
                false,
                "runtimes",
                Some("runtimes"),
            ),
            (
                "ns",
                s(&["keep."]),
                vec![],
                false,
                "keep.me",
                Some("keep.me"),
            ),
            (
                "ns",
                s(&["keep."]),
                vec![],
                false,
                "jvm.heap",
                Some("ns.jvm.heap"),
            ),
            // The filter list sees the name after the namespace is added.
            ("ns", vec![], s(&["ns.a"]), false, "a", None),
            ("ns", vec![], s(&["a"]), false, "a", Some("ns.a")),
            ("", vec![], s(&["a.b"]), false, "a.bc", Some("a.bc")),
            ("", vec![], s(&["a.b"]), true, "a.bc", None),
            ("", vec![], s(&[""]), true, "x", None),
            ("", vec![], s(&[""]), false, "x", Some("x")),
            // Both sides are compared as the intake stores them.
            ("", vec![], s(&["a-b"]), false, "a_b", None),
            ("", vec![], s(&["a_b"]), false, "a!b", None),
            (
                "",
                vec![],
                s(&["service_"]),
                true,
                "service.requests",
                Some("service.requests"),
            ),
            ("", vec![], s(&["service_"]), true, "service_requests", None),
        ];
        for (ns, excl, filter, prefix, name, want) in cases {
            let rules = MetricNameRules::new(ns, excl, &filter, prefix);
            assert_eq!(
                rules.apply(name).as_deref(),
                want,
                "{ns:?} {filter:?} {prefix} {name}"
            );
        }
    }
}
