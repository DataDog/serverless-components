// Copyright 2023-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The Go agent's other tracer endpoints (`pkg/trace/api/endpoints.go`): reverse proxies to
//! Datadog intakes (EVP, telemetry, debugger, symdb, OpenLineage, tracer flare) and the
//! DogStatsD proxy. Each answers with the intake's response. Profiling and pipeline stats go
//! through the `ProxyFlusher` instead.

use std::net::UdpSocket;
use std::time::Duration;

use http_body_util::BodyExt;
use hyper::{Response, StatusCode, http};
use libdd_networking::http_common;
use tracing::{debug, error};

use crate::config::Config;
use crate::http_utils::{build_client, log_and_create_http_response};

/// Headers the EVP proxy forwards (Go's `EvpProxyAllowedHeaders`).
pub const EVP_ALLOWED_HEADERS: [&str; 7] = [
    "Content-Type",
    "Accept-Encoding",
    "Content-Encoding",
    "User-Agent",
    "DD-CI-PROVIDER-NAME",
    "DD-EVP-ORIGIN",
    "DD-EVP-ORIGIN-VERSION",
];

const EVP_SUBDOMAIN_HEADER: &str = "X-Datadog-EVP-Subdomain";
const EVP_TIMEOUT: Duration = Duration::from_secs(30);
/// Go's default `DD_DOGSTATSD_BUFFER_SIZE`: lines are packed into datagrams up to this size.
const DOGSTATSD_PACKET_SIZE: usize = 8192;

/// Where a proxied request goes, from Go's per-endpoint URL templates. `None` when `path` is
/// not a proxy endpoint; `Err` when the request cannot be proxied.
pub fn proxy_target(
    path: &str,
    site: &str,
    evp_subdomain: Option<&str>,
    agent_version: &str,
) -> Option<Result<String, String>> {
    if let Some(rest) = path.strip_prefix("/telemetry/proxy/") {
        return Some(Ok(format!(
            "https://instrumentation-telemetry-intake.{site}/{rest}"
        )));
    }
    for v in ["v1", "v2", "v3", "v4"] {
        if let Some(rest) = path.strip_prefix(&format!("/evp_proxy/{v}/")) {
            return Some(evp_target(rest, site, evp_subdomain));
        }
    }
    let url = match path {
        "/debugger/v1/input" | "/debugger/v1/diagnostics" => {
            format!("https://http-intake.logs.{site}/api/v2/logs")
        }
        "/debugger/v2/input" | "/symdb/v1/input" => {
            format!("https://debugger-intake.{site}/api/v2/debugger")
        }
        "/openlineage/api/v1/lineage" => format!("https://data-obs-intake.{site}/api/v1/lineage"),
        "/tracer_flare/v1" => {
            let version = agent_version.replace('.', "-");
            format!("https://{version}-flare.{site}/api/ui/support/serverless/flare")
        }
        _ => return None,
    };
    Some(Ok(url))
}

/// Go's EVP checks: a subdomain of letters, digits and `_-.`, and a path of the same plus `/`.
fn evp_target(rest: &str, site: &str, subdomain: Option<&str>) -> Result<String, String> {
    let valid = |s: &str, extra: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c) || extra.contains(c))
    };
    let subdomain = match subdomain {
        None | Some("") => return Err("EVPProxy: no subdomain specified".into()),
        Some(s) if !valid(s, "") => return Err(format!("EVPProxy: invalid subdomain: {s}")),
        Some(s) => s,
    };
    if !valid(rest, "/") {
        return Err(format!("EVPProxy: invalid target path: /{rest}"));
    }
    Ok(format!("https://{subdomain}.{site}/{rest}"))
}

pub struct ReceiverProxy {
    client: reqwest::Client,
    site: String,
    api_key: Option<String>,
    agent_version: String,
    statsd_port: u16,
    profiling: Option<Profiling>,
}

/// Go's profiling reverse proxy, used when the config has `profiling_extra_tags`.
struct Profiling {
    url: String,
    api_key: Option<String>,
    /// The `X-Datadog-Additional-Tags` value, replacing the tracer's.
    tags: String,
}

impl ReceiverProxy {
    pub fn new(config: &Config) -> Self {
        let client = build_client(config.proxy_url.as_deref(), EVP_TIMEOUT).unwrap_or_else(|e| {
            error!("Unable to parse proxy configuration: {e}, no proxy will be used");
            reqwest::Client::new()
        });
        ReceiverProxy {
            client,
            site: config.dd_site.clone(),
            api_key: config.trace_intake.api_key().map(str::to_string),
            agent_version: config.info_version.clone().unwrap_or_default(),
            statsd_port: config.dd_dogstatsd_port,
            profiling: config.profiling_extra_tags.as_ref().map(|extra| Profiling {
                url: config.profiling_intake.url().to_string(),
                api_key: config.profiling_intake.api_key().map(str::to_string),
                tags: profile_tags(
                    &config.env,
                    config.info_version.as_deref().unwrap_or_default(),
                    extra,
                ),
            }),
        }
    }

    /// Serves `req` if its path is a proxy endpoint.
    pub async fn handle(
        &self,
        req: http_common::HttpRequest,
    ) -> Option<http::Result<http_common::HttpResponse>> {
        let path = req.uri().path().to_string();
        if path == "/dogstatsd/v1/proxy" || path == "/dogstatsd/v2/proxy" {
            return Some(self.dogstatsd(req).await);
        }
        if path == "/profiling/v1/input"
            && let Some(p) = &self.profiling
        {
            let tags = ("X-Datadog-Additional-Tags", p.tags.as_str());
            return Some(
                self.forward(req, p.url.clone(), false, p.api_key.as_deref(), Some(tags))
                    .await,
            );
        }
        let subdomain = req
            .headers()
            .get(EVP_SUBDOMAIN_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let target = proxy_target(&path, &self.site, subdomain.as_deref(), &self.agent_version)?;
        Some(match target {
            Ok(url) => {
                let evp = path.starts_with("/evp_proxy/");
                self.forward(req, url, evp, self.api_key.as_deref(), None)
                    .await
            }
            Err(e) => log_and_create_http_response(&e, StatusCode::BAD_GATEWAY),
        })
    }

    async fn forward(
        &self,
        req: http_common::HttpRequest,
        mut url: String,
        evp: bool,
        api_key: Option<&str>,
        set_header: Option<(&'static str, &str)>,
    ) -> http::Result<http_common::HttpResponse> {
        if let Some(q) = req.uri().query() {
            url = format!("{url}?{q}");
        }
        let (parts, body) = req.into_parts();
        let body = match body.collect().await {
            Ok(b) => b.to_bytes(),
            Err(e) => {
                return log_and_create_http_response(
                    &format!("Error reading proxied body: {e}"),
                    StatusCode::BAD_REQUEST,
                );
            }
        };
        let mut headers = reqwest::header::HeaderMap::new();
        for (k, v) in &parts.headers {
            let allowed = if evp {
                EVP_ALLOWED_HEADERS
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(k.as_str()))
            } else {
                k != hyper::header::HOST && k != hyper::header::CONTENT_LENGTH
            };
            if allowed {
                headers.append(k.clone(), v.clone());
            }
        }
        if let Some(Ok(key)) = api_key.map(str::parse) {
            headers.insert("DD-API-KEY", key);
        }
        if let Some((name, Ok(value))) = set_header.map(|(n, v)| (n, v.parse())) {
            headers.insert(name, value);
        }
        debug!("Proxying {} to {url}", parts.uri.path());
        match self
            .client
            .request(parts.method, &url)
            .headers(headers)
            .body(body)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let content_type = resp.headers().get(hyper::header::CONTENT_TYPE).cloned();
                let bytes = resp.bytes().await.unwrap_or_default();
                let mut builder = Response::builder().status(status);
                if let Some(ct) = content_type {
                    builder = builder.header(hyper::header::CONTENT_TYPE, ct);
                }
                builder.body(http_common::Body::from_bytes(bytes))
            }
            Err(e) => log_and_create_http_response(
                &format!("Error proxying to {url}: {e}"),
                StatusCode::BAD_GATEWAY,
            ),
        }
    }

    /// Go's DogStatsD proxy: the body's lines go to the local DogStatsD over UDP, packed into
    /// datagrams of at most 8192 bytes; empty lines are skipped.
    async fn dogstatsd(
        &self,
        req: http_common::HttpRequest,
    ) -> http::Result<http_common::HttpResponse> {
        if self.statsd_port == 0 {
            return log_and_create_http_response(
                "Agent dogstatsd UDP port not configured, but required for dogstatsd proxy.",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
        let body = match req.into_body().collect().await {
            Ok(b) => b.to_bytes(),
            Err(e) => {
                return log_and_create_http_response(
                    &format!("Error reading dogstatsd proxy body: {e}"),
                    StatusCode::BAD_REQUEST,
                );
            }
        };
        let sent = UdpSocket::bind("127.0.0.1:0").and_then(|sock| {
            for packet in pack_lines(&body, DOGSTATSD_PACKET_SIZE) {
                sock.send_to(&packet, ("127.0.0.1", self.statsd_port))?;
            }
            Ok(())
        });
        match sent {
            Ok(()) => Response::builder()
                .status(StatusCode::OK)
                .body(http_common::Body::empty()),
            Err(e) => log_and_create_http_response(
                &format!("Error sending to dogstatsd: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        }
    }
}

/// Go's profiling tags header: empty host, the default env, the agent version, then the
/// extra tags.
fn profile_tags(env: &str, agent_version: &str, extra: &[(String, String)]) -> String {
    let mut tags = format!("host:,default_env:{env},agent_version:{agent_version}");
    for (k, v) in extra {
        tags.push_str(&format!(",{k}:{v}"));
    }
    tags
}

/// Packs newline-separated lines into datagrams of at most `size` bytes (a longer line goes
/// alone), skipping empty lines.
fn pack_lines(body: &[u8], size: usize) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut packet: Vec<u8> = Vec::new();
    for line in body.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        if !packet.is_empty() && packet.len() + 1 + line.len() > size {
            packets.push(std::mem::take(&mut packet));
        }
        if line.len() > size {
            packets.push(line.to_vec());
            continue;
        }
        if !packet.is_empty() {
            packet.push(b'\n');
        }
        packet.extend_from_slice(line);
    }
    if !packet.is_empty() {
        packets.push(packet);
    }
    packets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_target_follows_go() {
        let site = "datadoghq.com";
        let cases: [(&str, Option<&str>, Option<Result<&str, ()>>); 10] = [
            (
                "/telemetry/proxy/api/v2/apmtelemetry",
                None,
                Some(Ok(
                    "https://instrumentation-telemetry-intake.datadoghq.com/api/v2/apmtelemetry",
                )),
            ),
            (
                "/evp_proxy/v2/api/v2/citestcycle",
                Some("citestcycle-intake"),
                Some(Ok(
                    "https://citestcycle-intake.datadoghq.com/api/v2/citestcycle",
                )),
            ),
            ("/evp_proxy/v4/api/v2/x", None, Some(Err(()))),
            ("/evp_proxy/v1/x", Some("evil.com/"), Some(Err(()))),
            ("/evp_proxy/v1/a?b", Some("api"), Some(Err(()))),
            (
                "/debugger/v1/diagnostics",
                None,
                Some(Ok("https://http-intake.logs.datadoghq.com/api/v2/logs")),
            ),
            (
                "/symdb/v1/input",
                None,
                Some(Ok("https://debugger-intake.datadoghq.com/api/v2/debugger")),
            ),
            (
                "/openlineage/api/v1/lineage",
                None,
                Some(Ok("https://data-obs-intake.datadoghq.com/api/v1/lineage")),
            ),
            (
                "/tracer_flare/v1",
                None,
                Some(Ok(
                    "https://7-86-1-flare.datadoghq.com/api/ui/support/serverless/flare",
                )),
            ),
            ("/v0.4/traces", None, None),
        ];
        for (path, sub, want) in cases {
            let got = proxy_target(path, site, sub, "7.86.1");
            let got = got.map(|r| r.map_err(|_| ()));
            let want = want.map(|r| r.map(str::to_string));
            assert_eq!(got, want, "{path}");
        }
    }

    #[test]
    fn profile_tags_follow_go() {
        let extra = [("_dd.origin".to_string(), "containerapp".to_string())];
        assert_eq!(
            profile_tags("none", "7.86.1", &extra),
            "host:,default_env:none,agent_version:7.86.1,_dd.origin:containerapp"
        );
    }

    #[test]
    fn pack_lines_follows_go() {
        let cases: [(&[u8], usize, Vec<&[u8]>); 4] = [
            (b"a:1|c\nb:2|c", 100, vec![b"a:1|c\nb:2|c"]),
            (b"a:1|c\n\nb:2|c\n", 5, vec![b"a:1|c", b"b:2|c"]),
            (b"long:1|c\nb", 4, vec![b"long:1|c", b"b"]),
            (b"", 10, vec![]),
        ];
        for (body, size, want) in cases {
            let want: Vec<Vec<u8>> = want.into_iter().map(<[u8]>::to_vec).collect();
            assert_eq!(pack_lines(body, size), want, "{body:?}");
        }
    }
}
