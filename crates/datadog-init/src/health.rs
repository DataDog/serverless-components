// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Go's health probe server (`DD_HEALTH_PORT`). Go's components start unhealthy and turn
//! healthy at the health catalog's first ping, 15s after start; nothing here pings, so the
//! answer depends only on time since start.

use std::convert::Infallible;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tracing::{debug, error, info};

/// Go's `pingFrequency`: components are unhealthy until the first ping.
const FIRST_PING: Duration = Duration::from_secs(15);

/// Go's liveness components in serverless-init (`health.RegisterLiveness`), in a fixed order
/// (Go's order is map order, so random).
const LIVE: &[&str] = &[
    "tagger-store",
    "workloadmeta-store",
    "workloadmeta-puller",
    "tagger-workloadmeta",
    "aggregator",
    "dogstatsd-main",
];

/// Go's readiness-only catalog: its own checker plus the forwarder.
const READY_ONLY: &[&str] = &["healthcheck", "forwarder"];

/// The port from `DD_HEALTH_PORT`; `None` (off) when unset, not a number, or 0 and below.
/// Go fails at startup on a port it can't bind; here that is logged and the probe stays off.
pub fn port(raw: Option<&str>) -> Option<u16> {
    let n: i64 = raw?.trim().parse().ok()?;
    u16::try_from(n).ok().filter(|p| *p > 0)
}

/// Status code, JSON body and unhealthy names Go answers on `path`, `elapsed` after start. `dogstatsd` is false
/// without an API key: Go then never starts DogStatsD, so `dogstatsd-main` never registers.
pub fn status(elapsed: Duration, path: &str, dogstatsd: bool) -> (u16, String, Vec<&'static str>) {
    let live: Vec<&'static str> = LIVE
        .iter()
        .copied()
        .filter(|c| dogstatsd || *c != "dogstatsd-main")
        .collect();
    let comps: Vec<&'static str> = match path {
        // The startup catalog is empty: Go returns no lists at all.
        "/startup" => {
            return (
                200,
                r#"{"Healthy":null,"Unhealthy":null}"#.to_string(),
                Vec::new(),
            );
        }
        "/ready" => live.iter().chain(READY_ONLY).copied().collect(),
        // "/live", "/" and every other path (Go's mux sends unknown paths to "/").
        _ => live,
    };
    // Each catalog's checker ("healthcheck") is healthy from the start.
    let mut healthy = vec!["healthcheck"];
    let mut unhealthy = Vec::new();
    for c in comps {
        if c == "healthcheck" || elapsed >= FIRST_PING {
            healthy.push(c);
        } else {
            unhealthy.push(c);
        }
    }
    let code = if unhealthy.is_empty() { 200 } else { 500 };
    let body = format!(
        r#"{{"Healthy":{},"Unhealthy":{}}}"#,
        json_list(&healthy),
        json_list(&unhealthy)
    );
    (code, body, unhealthy)
}

/// Go's JSON for a string slice: `null` when empty (a nil slice).
fn json_list(items: &[&str]) -> String {
    if items.is_empty() {
        return "null".to_string();
    }
    let quoted: Vec<String> = items.iter().map(|s| format!("\"{s}\"")).collect();
    format!("[{}]", quoted.join(","))
}

/// Binds 0.0.0.0:`port` and serves the probe in the background. `DD_LOG_ALL_GOROUTINES_WHEN_UNHEALTHY`
/// has no Rust equivalent (no goroutine stacks) and is not read.
pub async fn start(port: u16, dogstatsd: bool) {
    let started = Instant::now();
    let listener = match TcpListener::bind(("0.0.0.0", port)).await {
        Ok(l) => l,
        Err(e) => {
            error!("health probe: cannot listen on port {port}: {e}");
            return;
        }
    };
    debug!("Health check listening on port {port}");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| async move {
                    let (code, body, failed) =
                        status(started.elapsed(), req.uri().path(), dogstatsd);
                    if !failed.is_empty() {
                        info!("Healthcheck failed on: [{}]", failed.join(" "));
                    }
                    let mut resp = Response::new(Full::new(Bytes::from(body)));
                    *resp.status_mut() =
                        StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                    // Go sniffs the body and finds plain text.
                    resp.headers_mut().insert(
                        CONTENT_TYPE,
                        HeaderValue::from_static("text/plain; charset=utf-8"),
                    );
                    Ok::<_, Infallible>(resp)
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_decision() {
        let cases = [
            (None, None),
            (Some(""), None),
            (Some("0"), None),
            (Some("-1"), None),
            (Some("abc"), None),
            (Some("70000"), None),
            (Some("5555"), Some(5555)),
            (Some(" 5555 "), Some(5555)),
        ];
        for (raw, want) in cases {
            assert_eq!(port(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn status_decision() {
        let early = Duration::from_secs(1);
        let late = Duration::from_secs(16);
        let live_early = r#"{"Healthy":["healthcheck"],"Unhealthy":["tagger-store","workloadmeta-store","workloadmeta-puller","tagger-workloadmeta","aggregator","dogstatsd-main"]}"#;
        let live_late = r#"{"Healthy":["healthcheck","tagger-store","workloadmeta-store","workloadmeta-puller","tagger-workloadmeta","aggregator","dogstatsd-main"],"Unhealthy":null}"#;
        let startup = r#"{"Healthy":null,"Unhealthy":null}"#;
        let cases = [
            (early, "/live", true, 500, live_early),
            (early, "/", true, 500, live_early),
            (early, "/anything", true, 500, live_early),
            (early, "/startup", true, 200, startup),
            (
                early,
                "/ready",
                true,
                500,
                r#"{"Healthy":["healthcheck","healthcheck"],"Unhealthy":["tagger-store","workloadmeta-store","workloadmeta-puller","tagger-workloadmeta","aggregator","dogstatsd-main","forwarder"]}"#,
            ),
            (late, "/live", true, 200, live_late),
            (late, "/", true, 200, live_late),
            (late, "/startup", true, 200, startup),
            (
                late,
                "/ready",
                true,
                200,
                r#"{"Healthy":["healthcheck","tagger-store","workloadmeta-store","workloadmeta-puller","tagger-workloadmeta","aggregator","dogstatsd-main","healthcheck","forwarder"],"Unhealthy":null}"#,
            ),
            (
                early,
                "/live",
                false,
                500,
                r#"{"Healthy":["healthcheck"],"Unhealthy":["tagger-store","workloadmeta-store","workloadmeta-puller","tagger-workloadmeta","aggregator"]}"#,
            ),
        ];
        for (elapsed, path, dsd, code, body) in cases {
            let (got_code, got_body, failed) = status(elapsed, path, dsd);
            assert_eq!(
                (got_code, got_body.as_str()),
                (code, body),
                "{elapsed:?} {path} {dsd}"
            );
            assert_eq!(failed.is_empty(), code == 200, "{elapsed:?} {path} {dsd}");
        }
    }
}
