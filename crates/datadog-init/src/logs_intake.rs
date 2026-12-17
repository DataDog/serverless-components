// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Where and how Go serverless-init sends logs (`BuildServerlessEndpoints`): the main
//! endpoint (Observability Pipelines Worker, `logs_dd_url`, `logs_config.dd_url` or
//! `http-intake.logs.<site>`), `logs_config.additional_endpoints`, compression and
//! `batch_wait`.

use std::time::Duration;

use datadog_logs_agent::{CompressionKind, LogsAdditionalEndpoint};
use serde_json::Value;
use tracing::warn;

use crate::metrics::parse_bool;

/// Go's `constants.DefaultBatchWait`.
const DEFAULT_BATCH_WAIT: Duration = Duration::from_secs(5);
const DEFAULT_SITE: &str = "datadoghq.com";

#[derive(Debug, PartialEq)]
pub struct Intake {
    pub main_url: String,
    pub additional: Vec<LogsAdditionalEndpoint>,
    pub use_compression: bool,
    pub kind: CompressionKind,
    pub level: i32,
    pub batch_wait: Duration,
}

/// A parsed endpoint address, like Go's `Endpoint` host, port, path prefix and `useSSL`.
#[derive(Debug, PartialEq)]
struct Address {
    host: String,
    port: i64,
    path: String,
    ssl: bool,
}

impl Address {
    /// Go's `buildURL` for the v2 intake: `scheme://host[:port]<path>/api/v2/logs`.
    fn url(&self) -> String {
        let scheme = if self.ssl { "https" } else { "http" };
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let port = if self.port == 0 {
            String::new()
        } else {
            format!(":{}", self.port)
        };
        format!("{scheme}://{host}{port}{}/api/v2/logs", self.path)
    }
}

/// Go's `buildHTTPEndpoints` with serverless settings, plus the batch settings.
pub fn intake(api_key: &str, get: &impl Fn(&str) -> Option<String>) -> Result<Intake, String> {
    let non_empty = |k: &str| get(k).filter(|v| !v.is_empty());
    let flag = |k: &str| parse_bool(get(k).as_deref());
    let no_ssl = flag("DD_LOGS_CONFIG_LOGS_NO_SSL");

    let opw_url = non_empty("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_URL")
        .or_else(|| non_empty("DD_VECTOR_LOGS_URL"));
    let opw_on =
        flag("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_ENABLED") || flag("DD_VECTOR_LOGS_ENABLED");
    let dual_ship = flag("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_DUAL_SHIP")
        || flag("DD_VECTOR_LOGS_DUAL_SHIP");

    let mut main: Option<Address> = None;
    let mut additional = Vec::new();
    if let (true, Some(raw)) = (opw_on, opw_url) {
        // Go keeps only the worker's host, port and scheme: a path in the URL is dropped.
        let mut opw = parse_address_with_scheme(&raw, no_ssl, true)
            .map_err(|e| format!("could not parse {raw}: {e}"))?;
        opw.path = String::new();
        if dual_ship {
            additional.push(LogsAdditionalEndpoint {
                api_key: api_key.to_string(),
                url: opw.url(),
                is_reliable: flag("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_DUAL_SHIP_RELIABLE")
                    || flag("DD_VECTOR_LOGS_DUAL_SHIP_RELIABLE"),
            });
        } else {
            main = Some(opw);
        }
    }
    let main = match main {
        Some(m) => m,
        None => match non_empty("DD_LOGS_CONFIG_LOGS_DD_URL") {
            Some(raw) => parse_address_with_scheme(&raw, no_ssl, true)
                .map_err(|e| format!("could not parse {raw}: {e}"))?,
            None => {
                let raw = non_empty("DD_LOGS_CONFIG_DD_URL").unwrap_or_else(|| {
                    format!(
                        "http-intake.logs.{}",
                        site(&non_empty("DD_SITE").unwrap_or_else(|| DEFAULT_SITE.to_string()))
                    )
                });
                let mut a = parse_address_with_scheme(&raw, false, false)
                    .map_err(|e| format!("could not parse {raw}: {e}"))?;
                a.path = String::new();
                a
            }
        },
    };

    let configured = additional_endpoints(get("DD_LOGS_CONFIG_ADDITIONAL_ENDPOINTS").as_deref());
    let has_additional = !configured.is_empty();
    additional.extend(configured.into_iter().map(|e| {
        LogsAdditionalEndpoint {
            url: Address {
                ssl: e.use_ssl.unwrap_or(main.ssl),
                host: e.host,
                port: e.port,
                path: e.path_prefix,
            }
            .url(),
            api_key: e.api_key,
            is_reliable: e.is_reliable.unwrap_or(true),
        }
    }));

    let kind = compression_kind(
        non_empty("DD_LOGS_CONFIG_COMPRESSION_KIND").as_deref(),
        has_additional,
    );
    let level_key = match kind {
        CompressionKind::Zstd => "DD_LOGS_CONFIG_ZSTD_COMPRESSION_LEVEL",
        CompressionKind::Gzip => "DD_LOGS_CONFIG_COMPRESSION_LEVEL",
    };
    let level = match non_empty(level_key) {
        Some(v) => v.trim().parse().unwrap_or(0),
        None if kind == CompressionKind::Zstd => 1,
        None => 6,
    };

    Ok(Intake {
        main_url: main.url(),
        additional,
        use_compression: non_empty("DD_LOGS_CONFIG_USE_COMPRESSION")
            .is_none_or(|v| parse_bool(Some(&v))),
        kind,
        level,
        batch_wait: batch_wait(non_empty("DD_LOGS_CONFIG_BATCH_WAIT").as_deref()),
    })
}

/// Go's `BuildURLWithPrefix` site: trimmed and lowercased, and a well-known Datadog site gets
/// a trailing dot (`convert_dd_site_fqdn.enabled` is on by default).
fn site(raw: &str) -> String {
    let mut site = raw.trim().to_ascii_lowercase();
    let well_known = [
        "datadoghq.com",
        "datadoghq.eu",
        "datad0g.com",
        "datad0g.eu",
        "ddog-gov.com",
    ];
    if well_known.iter().any(|s| site.ends_with(s)) {
        site.push('.');
    }
    site
}

/// Go's `compressionKind`: gzip when additional endpoints are set and no kind is configured,
/// else `zstd` or `gzip` as configured, else zstd with a warning.
fn compression_kind(configured: Option<&str>, has_additional: bool) -> CompressionKind {
    match configured {
        None if has_additional => CompressionKind::Gzip,
        None | Some("zstd") => CompressionKind::Zstd,
        Some("gzip") => CompressionKind::Gzip,
        Some(other) => {
            warn!(
                "Invalid compression kind: '{other}', falling back to default compression: 'zstd' "
            );
            CompressionKind::Zstd
        }
    }
}

/// Go's `batchWait`: seconds in [0.1, 10], else 5 s with a warning.
fn batch_wait(raw: Option<&str>) -> Duration {
    let secs = raw.map_or(5.0, |v| v.trim().parse::<f64>().unwrap_or(0.0));
    if (0.1..=10.0).contains(&secs) {
        Duration::from_secs_f64(secs)
    } else {
        warn!("Invalid logs_config.batch_wait: {secs} should be in [0.1, 10], fallback on 5");
        DEFAULT_BATCH_WAIT
    }
}

/// Go's `parseAddressWithScheme`: `http(s)://` URLs keep their scheme, host, port and path
/// (the legacy paths `/v1/input` and `/api/v2/logs` count as none); anything else is
/// `host:port` (`need_port`, Go's `parseAddress`) or a bare host (`parseAddressAsHost`), over
/// HTTPS unless `no_ssl`.
fn parse_address_with_scheme(raw: &str, no_ssl: bool, need_port: bool) -> Result<Address, String> {
    let (ssl, rest) = if let Some(rest) = raw.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = raw.strip_prefix("http://") {
        (false, rest)
    } else if need_port {
        let (host, port) =
            split_host_port(raw).map_err(|e| format!("could not parse {raw}: {e}"))?;
        return Ok(Address {
            host,
            port,
            path: String::new(),
            ssl: !no_ssl,
        });
    } else {
        return Ok(Address {
            host: raw.to_string(),
            port: 0,
            path: String::new(),
            ssl: !no_ssl,
        });
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let rest = &rest[..end];
    let (authority, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let (host, port) = match authority.strip_prefix('[').and_then(|a| a.split_once(']')) {
        Some((host, port)) => (host, port.strip_prefix(':').unwrap_or("")),
        None => authority.rsplit_once(':').unwrap_or((authority, "")),
    };
    let port = if port.is_empty() {
        0
    } else {
        port.parse()
            .map_err(|_| format!("parse \"{raw}\": invalid port \":{port}\" after host"))?
    };
    let path = if path == "/v1/input" || path == "/api/v2/logs" {
        ""
    } else {
        path
    };
    Ok(Address {
        host: host.to_string(),
        port,
        path: path.to_string(),
        ssl,
    })
}

/// Go's `net.SplitHostPort` followed by `strconv.Atoi` on the port.
fn split_host_port(raw: &str) -> Result<(String, i64), String> {
    let (host, port) = if let Some(rest) = raw.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or("missing ']' in address")?;
        let port = after.strip_prefix(':').ok_or("missing port in address")?;
        (host, port)
    } else {
        let (host, port) = raw.rsplit_once(':').ok_or("missing port in address")?;
        if host.contains(':') {
            return Err("too many colons in address".to_string());
        }
        (host, port)
    };
    let port = port
        .parse()
        .map_err(|_| format!("strconv.Atoi: parsing \"{port}\": invalid syntax"))?;
    Ok((host.to_string(), port))
}

/// One `logs_config.additional_endpoints` entry, as Go's `unmarshalEndpoint` reads it.
#[derive(Debug, Default, PartialEq)]
struct RawEndpoint {
    api_key: String,
    host: String,
    port: i64,
    path_prefix: String,
    use_ssl: Option<bool>,
    is_reliable: Option<bool>,
}

/// Go's `encoding/json` into `[]unmarshalEndpoint`: keys match case-insensitively, a field of
/// the wrong type is skipped (Go decodes the rest and warns), and anything but an array is
/// none.
fn additional_endpoints(raw: Option<&str>) -> Vec<RawEndpoint> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return Vec::new();
    };
    let items = match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(items)) => items,
        Ok(Value::Null) => return Vec::new(),
        Ok(_) => {
            warn!("Could not parse additional_endpoints for logs: not a list");
            return Vec::new();
        }
        Err(e) => {
            warn!("Could not parse additional_endpoints for logs: {e}");
            return Vec::new();
        }
    };
    let mut bad_field = false;
    let endpoints = items
        .iter()
        .map(|item| {
            let mut e = RawEndpoint::default();
            let Value::Object(fields) = item else {
                bad_field |= !item.is_null();
                return e;
            };
            for (key, value) in fields {
                let ok = match key.to_ascii_lowercase().as_str() {
                    "api_key" => value.as_str().map(|v| e.api_key = v.to_string()).is_some(),
                    "host" => value.as_str().map(|v| e.host = v.to_string()).is_some(),
                    "path_prefix" => value
                        .as_str()
                        .map(|v| e.path_prefix = v.to_string())
                        .is_some(),
                    "port" => value.as_i64().map(|v| e.port = v).is_some(),
                    "use_ssl" => bool_field(value).map(|v| e.use_ssl = v).is_some(),
                    "is_reliable" => bool_field(value).map(|v| e.is_reliable = v).is_some(),
                    _ => true,
                };
                bad_field |= !ok;
            }
            e
        })
        .collect();
    if bad_field {
        warn!("Could not parse additional_endpoints for logs: a field has the wrong type");
    }
    endpoints
}

/// A `*bool` field: `null` leaves it unset.
fn bool_field(value: &Value) -> Option<Option<bool>> {
    match value {
        Value::Null => Some(None),
        Value::Bool(b) => Some(Some(*b)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn run(env: &[(&str, &str)]) -> Result<Intake, String> {
        let env: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        intake("main-key", &|k: &str| env.get(k).cloned())
    }

    #[test]
    fn main_url_like_go() {
        let cases: [(&[(&str, &str)], Result<&str, &str>); 16] = [
            (
                &[],
                Ok("https://http-intake.logs.datadoghq.com./api/v2/logs"),
            ),
            (
                &[("DD_SITE", " US3.datadoghq.com ")],
                Ok("https://http-intake.logs.us3.datadoghq.com./api/v2/logs"),
            ),
            (
                &[("DD_SITE", "example.com")],
                Ok("https://http-intake.logs.example.com/api/v2/logs"),
            ),
            (
                &[("DD_LOGS_CONFIG_DD_URL", "custom.example")],
                Ok("https://custom.example/api/v2/logs"),
            ),
            (
                &[("DD_LOGS_CONFIG_DD_URL", "http://custom.example:81/x")],
                Ok("http://custom.example:81/api/v2/logs"),
            ),
            (
                &[("DD_LOGS_CONFIG_LOGS_DD_URL", "http://fakeintake:80")],
                Ok("http://fakeintake:80/api/v2/logs"),
            ),
            (
                &[("DD_LOGS_CONFIG_LOGS_DD_URL", "https://proxy.example/prefix")],
                Ok("https://proxy.example/prefix/api/v2/logs"),
            ),
            (
                &[(
                    "DD_LOGS_CONFIG_LOGS_DD_URL",
                    "https://proxy.example/api/v2/logs",
                )],
                Ok("https://proxy.example/api/v2/logs"),
            ),
            (
                &[(
                    "DD_LOGS_CONFIG_LOGS_DD_URL",
                    "http://proxy.example/v1/input?x=1",
                )],
                Ok("http://proxy.example/api/v2/logs"),
            ),
            (
                &[("DD_LOGS_CONFIG_LOGS_DD_URL", "intake.example:443")],
                Ok("https://intake.example:443/api/v2/logs"),
            ),
            (
                &[
                    ("DD_LOGS_CONFIG_LOGS_DD_URL", "fakeintake:80"),
                    ("DD_LOGS_CONFIG_LOGS_NO_SSL", "true"),
                ],
                Ok("http://fakeintake:80/api/v2/logs"),
            ),
            (
                &[("DD_LOGS_CONFIG_LOGS_DD_URL", "intake.example")],
                Err(
                    "could not parse intake.example: could not parse intake.example: missing port in address",
                ),
            ),
            // OPW replaces the main endpoint (path dropped) only when enabled and its URL is set.
            (
                &[
                    ("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_ENABLED", "true"),
                    (
                        "DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_URL",
                        "http://opw:8282/some/path",
                    ),
                    ("DD_LOGS_CONFIG_LOGS_DD_URL", "http://fakeintake:80"),
                ],
                Ok("http://opw:8282/api/v2/logs"),
            ),
            (
                &[("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_ENABLED", "true")],
                Ok("https://http-intake.logs.datadoghq.com./api/v2/logs"),
            ),
            (
                &[
                    ("DD_VECTOR_LOGS_ENABLED", "1"),
                    ("DD_VECTOR_LOGS_URL", "opw:8282"),
                ],
                Ok("https://opw:8282/api/v2/logs"),
            ),
            (
                &[
                    ("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_ENABLED", "true"),
                    ("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_URL", "opw"),
                ],
                Err("could not parse opw: could not parse opw: missing port in address"),
            ),
        ];
        for (env, want) in cases {
            assert_eq!(
                run(env).map(|i| i.main_url),
                want.map(str::to_string).map_err(str::to_string),
                "{env:?}"
            );
        }
    }

    #[test]
    fn additional_endpoints_like_go() {
        let ep = |key: &str, url: &str, reliable: bool| LogsAdditionalEndpoint {
            api_key: key.to_string(),
            url: url.to_string(),
            is_reliable: reliable,
        };
        let cases: [(&[(&str, &str)], Vec<LogsAdditionalEndpoint>); 6] = [
            (&[], vec![]),
            (
                &[("DD_LOGS_CONFIG_ADDITIONAL_ENDPOINTS", "not json")],
                vec![],
            ),
            (
                &[("DD_LOGS_CONFIG_ADDITIONAL_ENDPOINTS", r#"{"api_key":"k"}"#)],
                vec![],
            ),
            // Keys match in any case; no port means none; the scheme follows the main endpoint.
            (
                &[
                    ("DD_LOGS_CONFIG_LOGS_DD_URL", "http://fakeintake:80"),
                    (
                        "DD_LOGS_CONFIG_ADDITIONAL_ENDPOINTS",
                        r#"[{"api_key":"k2","Host":"extra","Port":81,"is_reliable":false},{"API_KEY":"k3","host":"other","path_prefix":"/p","use_ssl":true}]"#,
                    ),
                ],
                vec![
                    ep("k2", "http://extra:81/api/v2/logs", false),
                    ep("k3", "https://other/p/api/v2/logs", true),
                ],
            ),
            // A field of the wrong type is skipped; the rest of the entry is kept.
            (
                &[(
                    "DD_LOGS_CONFIG_ADDITIONAL_ENDPOINTS",
                    r#"[{"api_key":"k","host":"h","Port":"443"}]"#,
                )],
                vec![ep("k", "https://h/api/v2/logs", true)],
            ),
            // OPW dual-ship comes first, with the main API key.
            (
                &[
                    ("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_ENABLED", "true"),
                    (
                        "DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_URL",
                        "http://opw:8282/x",
                    ),
                    ("DD_OBSERVABILITY_PIPELINES_WORKER_LOGS_DUAL_SHIP", "true"),
                    (
                        "DD_LOGS_CONFIG_ADDITIONAL_ENDPOINTS",
                        r#"[{"api_key":"k","host":"h","port":443}]"#,
                    ),
                ],
                vec![
                    ep("main-key", "http://opw:8282/api/v2/logs", false),
                    ep("k", "https://h:443/api/v2/logs", true),
                ],
            ),
        ];
        for (env, want) in cases {
            assert_eq!(run(env).map(|i| i.additional), Ok(want), "{env:?}");
        }
    }

    #[test]
    fn compression_like_go() {
        let extra = (
            "DD_LOGS_CONFIG_ADDITIONAL_ENDPOINTS",
            r#"[{"api_key":"k","host":"h"}]"#,
        );
        let cases: [(&[(&str, &str)], (bool, CompressionKind, i32)); 9] = [
            (&[], (true, CompressionKind::Zstd, 1)),
            (
                &[("DD_LOGS_CONFIG_ZSTD_COMPRESSION_LEVEL", "3")],
                (true, CompressionKind::Zstd, 3),
            ),
            (
                &[("DD_LOGS_CONFIG_ZSTD_COMPRESSION_LEVEL", "high")],
                (true, CompressionKind::Zstd, 0),
            ),
            (
                &[("DD_LOGS_CONFIG_COMPRESSION_KIND", "gzip")],
                (true, CompressionKind::Gzip, 6),
            ),
            (
                &[
                    ("DD_LOGS_CONFIG_COMPRESSION_KIND", "gzip"),
                    ("DD_LOGS_CONFIG_COMPRESSION_LEVEL", "9"),
                ],
                (true, CompressionKind::Gzip, 9),
            ),
            (
                &[("DD_LOGS_CONFIG_COMPRESSION_KIND", "GZIP")],
                (true, CompressionKind::Zstd, 1),
            ),
            (&[extra], (true, CompressionKind::Gzip, 6)),
            (
                &[extra, ("DD_LOGS_CONFIG_COMPRESSION_KIND", "zstd")],
                (true, CompressionKind::Zstd, 1),
            ),
            (
                &[("DD_LOGS_CONFIG_USE_COMPRESSION", "false")],
                (false, CompressionKind::Zstd, 1),
            ),
        ];
        for (env, want) in cases {
            assert_eq!(
                run(env).map(|i| (i.use_compression, i.kind, i.level)),
                Ok(want),
                "{env:?}"
            );
        }
    }

    #[test]
    fn batch_wait_like_go() {
        let cases = [
            (None, Duration::from_secs(5)),
            (Some("1"), Duration::from_secs(1)),
            (Some("0.1"), Duration::from_millis(100)),
            (Some("10"), Duration::from_secs(10)),
            (Some("0.05"), Duration::from_secs(5)),
            (Some("11"), Duration::from_secs(5)),
            (Some("soon"), Duration::from_secs(5)),
        ];
        for (raw, want) in cases {
            assert_eq!(batch_wait(raw), want, "{raw:?}");
        }
    }
}
