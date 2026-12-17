// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! OTLP/HTTP receiver (`DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_ENDPOINT`), a small part of Go's
//! embedded OTel pipeline. `POST /v1/metrics` in protobuf or JSON: gauges and sums mapped like
//! opentelemetry-mapping-go and added to the agent's own metric aggregator. `POST /v1/traces`
//! goes to the trace agent's OTLP handler. One listener serves both, as in Go.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use dogstatsd::aggregator::AggregatorHandle;
use dogstatsd::metric::{Metric, MetricValue, SortedTags};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use prost::Message as _;
use serde_json::Value;
use tracing::{debug, error};

// The OTLP metrics protobuf messages, only the fields read here.
#[derive(Clone, PartialEq, prost::Message)]
struct ExportRequest {
    #[prost(message, repeated, tag = "1")]
    resource_metrics: Vec<ResourceMetrics>,
}
#[derive(Clone, PartialEq, prost::Message)]
struct ResourceMetrics {
    #[prost(message, repeated, tag = "2")]
    scope_metrics: Vec<ScopeMetrics>,
}
#[derive(Clone, PartialEq, prost::Message)]
struct ScopeMetrics {
    #[prost(message, optional, tag = "1")]
    scope: Option<Scope>,
    #[prost(message, repeated, tag = "2")]
    metrics: Vec<OtlpMetric>,
}
#[derive(Clone, PartialEq, prost::Message)]
struct Scope {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(string, tag = "2")]
    version: String,
}
#[derive(Clone, PartialEq, prost::Message)]
struct OtlpMetric {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, optional, tag = "5")]
    gauge: Option<Points>,
    #[prost(message, optional, tag = "7")]
    sum: Option<Points>,
}
/// A `Gauge` or a `Sum` (a gauge has no temporality or monotonic flag).
#[derive(Clone, PartialEq, prost::Message)]
struct Points {
    #[prost(message, repeated, tag = "1")]
    data_points: Vec<NumberDataPoint>,
    #[prost(int32, tag = "2")]
    aggregation_temporality: i32,
    #[prost(bool, tag = "3")]
    is_monotonic: bool,
}
#[derive(Clone, PartialEq, prost::Message)]
struct NumberDataPoint {
    #[prost(message, repeated, tag = "7")]
    attributes: Vec<KeyValue>,
    #[prost(fixed64, tag = "3")]
    time_unix_nano: u64,
    #[prost(double, optional, tag = "4")]
    as_double: Option<f64>,
    #[prost(sfixed64, optional, tag = "6")]
    as_int: Option<i64>,
}
#[derive(Clone, PartialEq, prost::Message)]
struct KeyValue {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(message, optional, tag = "2")]
    value: Option<AnyValue>,
}
#[derive(Clone, PartialEq, prost::Message)]
struct AnyValue {
    #[prost(string, optional, tag = "1")]
    string_value: Option<String>,
    #[prost(bool, optional, tag = "2")]
    bool_value: Option<bool>,
    #[prost(int64, optional, tag = "3")]
    int_value: Option<i64>,
    #[prost(double, optional, tag = "4")]
    double_value: Option<f64>,
}

const DELTA: i32 = 1;

/// Previous values of cumulative monotonic sums, by name and tags.
type Previous = Arc<Mutex<HashMap<(String, String), f64>>>;

/// Listens on `endpoint` (`host:port`) in the background. Traces are forwarded to the trace
/// receiver on `receiver_port`.
pub fn start(endpoint: String, handle: AggregatorHandle, receiver_port: u16) {
    let previous = Previous::default();
    let client = reqwest::Client::new();
    let traces_url = format!("http://127.0.0.1:{receiver_port}/v0.7/traces");
    tokio::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(&endpoint).await {
            Ok(l) => l,
            Err(e) => {
                error!("datadog-init: OTLP receiver can't listen on {endpoint}: {e}");
                return;
            }
        };
        debug!("datadog-init: OTLP HTTP receiver listening on {endpoint}");
        while let Ok((stream, _)) = listener.accept().await {
            let (handle, previous) = (handle.clone(), previous.clone());
            let (client, traces_url) = (client.clone(), traces_url.clone());
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let (handle, previous) = (handle.clone(), previous.clone());
                    let (client, traces_url) = (client.clone(), traces_url.clone());
                    async move {
                        if req.uri().path() == "/v1/traces" {
                            datadog_trace_agent::otlp::handle(req, client, traces_url).await
                        } else {
                            serve(req, handle, previous).await
                        }
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
}

async fn serve(
    req: Request<Incoming>,
    handle: AggregatorHandle,
    previous: Previous,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let reply = |status: StatusCode, body: &str| {
        Ok(Response::builder()
            .status(status)
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap_or_default())
    };
    if req.method() != Method::POST || req.uri().path() != "/v1/metrics" {
        return reply(StatusCode::NOT_FOUND, "");
    }
    let json = req
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let Ok(body) = req.collect().await.map(|b| b.to_bytes()) else {
        return reply(StatusCode::BAD_REQUEST, "");
    };
    let request = if json {
        serde_json::from_slice::<Value>(&body)
            .map_err(|e| e.to_string())
            .map(|v| from_json(&v))
    } else {
        ExportRequest::decode(body.as_ref()).map_err(|e| e.to_string())
    };
    let request = match request {
        Ok(r) => r,
        Err(e) => return reply(StatusCode::BAD_REQUEST, &e),
    };
    let metrics = {
        let mut previous = previous
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map(&request, &mut previous)
    };
    if let Err(e) = handle.insert_batch(metrics) {
        debug!("datadog-init: OTLP metrics not added: {e}");
    }
    reply(StatusCode::OK, if json { "{}" } else { "" })
}

/// Maps gauges and sums like opentelemetry-mapping-go: gauges and non-monotonic sums are
/// gauges, delta monotonic sums are counts, cumulative monotonic sums are counts of the
/// change since the previous point (the first point and a decrease only set the baseline).
/// Tags: point attributes, then the instrumentation scope name and version (`n/a` if empty).
/// Other metric types are dropped.
fn map(request: &ExportRequest, previous: &mut HashMap<(String, String), f64>) -> Vec<Metric> {
    let mut out = Vec::new();
    let scopes = request
        .resource_metrics
        .iter()
        .flat_map(|r| &r.scope_metrics);
    for scope_metrics in scopes {
        let scope = scope_metrics.scope.clone().unwrap_or_default();
        let or_na = |s: &str| {
            if s.is_empty() {
                "n/a".to_string()
            } else {
                s.to_string()
            }
        };
        let scope_tags = [
            format!("instrumentation_scope:{}", or_na(&scope.name)),
            format!("instrumentation_scope_version:{}", or_na(&scope.version)),
        ];
        for m in &scope_metrics.metrics {
            let (points, is_sum) = match (&m.gauge, &m.sum) {
                (Some(g), _) => (g, false),
                (None, Some(s)) => (s, true),
                (None, None) => {
                    debug!(
                        "datadog-init: OTLP metric {} has an unsupported type",
                        m.name
                    );
                    continue;
                }
            };
            for p in &points.data_points {
                let Some(v) = p.as_double.or(p.as_int.map(|i| i as f64)) else {
                    continue;
                };
                let mut tags: Vec<String> = p.attributes.iter().map(tag).collect();
                tags.extend(scope_tags.iter().cloned());
                let tags = tags.join(",");
                let value = if !is_sum || !points.is_monotonic {
                    MetricValue::gauge(v)
                } else if points.aggregation_temporality == DELTA {
                    MetricValue::count(v)
                } else {
                    match previous.insert((m.name.clone(), tags.clone()), v) {
                        Some(prev) if v >= prev => MetricValue::count(v - prev),
                        _ => continue,
                    }
                };
                let ts = i64::try_from(p.time_unix_nano / 1_000_000_000)
                    .ok()
                    .filter(|t| *t > 0);
                out.push(Metric::new(
                    m.name.as_str().into(),
                    value,
                    SortedTags::parse(&tags).ok(),
                    ts,
                ));
            }
        }
    }
    out
}

fn tag(kv: &KeyValue) -> String {
    let v = kv.value.clone().unwrap_or_default();
    let value = if let Some(s) = v.string_value {
        s
    } else if let Some(b) = v.bool_value {
        b.to_string()
    } else if let Some(i) = v.int_value {
        i.to_string()
    } else if let Some(d) = v.double_value {
        d.to_string()
    } else {
        String::new()
    };
    format!("{}:{value}", kv.key)
}

/// OTLP/JSON (lowerCamelCase keys, 64-bit integers as strings) into the protobuf messages.
fn from_json(v: &Value) -> ExportRequest {
    let list = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let text = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let int = |v: &Value, k: &str| {
        v.get(k).and_then(|x| {
            x.as_i64()
                .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        })
    };
    let points = |p: &Value| Points {
        data_points: list(p, "dataPoints")
            .iter()
            .map(|d| NumberDataPoint {
                attributes: attributes(&list(d, "attributes")),
                time_unix_nano: int(d, "timeUnixNano")
                    .and_then(|t| u64::try_from(t).ok())
                    .unwrap_or_default(),
                as_double: d.get("asDouble").and_then(Value::as_f64),
                as_int: int(d, "asInt"),
            })
            .collect(),
        aggregation_temporality: int(p, "aggregationTemporality")
            .and_then(|t| i32::try_from(t).ok())
            .unwrap_or_default(),
        is_monotonic: p
            .get("isMonotonic")
            .and_then(Value::as_bool)
            .unwrap_or_default(),
    };
    ExportRequest {
        resource_metrics: list(v, "resourceMetrics")
            .iter()
            .map(|r| ResourceMetrics {
                scope_metrics: list(r, "scopeMetrics")
                    .iter()
                    .map(|s| ScopeMetrics {
                        scope: s.get("scope").map(|sc| Scope {
                            name: text(sc, "name"),
                            version: text(sc, "version"),
                        }),
                        metrics: list(s, "metrics")
                            .iter()
                            .map(|m| OtlpMetric {
                                name: text(m, "name"),
                                gauge: m.get("gauge").map(points),
                                sum: m.get("sum").map(points),
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn attributes(list: &[Value]) -> Vec<KeyValue> {
    list.iter()
        .map(|kv| {
            let v = kv.get("value").cloned().unwrap_or_default();
            KeyValue {
                key: kv
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                value: Some(AnyValue {
                    string_value: v
                        .get("stringValue")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    bool_value: v.get("boolValue").and_then(Value::as_bool),
                    int_value: v.get("intValue").and_then(|x| {
                        x.as_i64()
                            .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
                    }),
                    double_value: v.get("doubleValue").and_then(Value::as_f64),
                }),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(v: f64, attrs: &[(&str, &str)]) -> NumberDataPoint {
        NumberDataPoint {
            attributes: attrs
                .iter()
                .map(|(k, v)| KeyValue {
                    key: k.to_string(),
                    value: Some(AnyValue {
                        string_value: Some(v.to_string()),
                        ..Default::default()
                    }),
                })
                .collect(),
            time_unix_nano: 0,
            as_double: Some(v),
            as_int: None,
        }
    }

    fn request(metric: OtlpMetric, scope: Option<Scope>) -> ExportRequest {
        ExportRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    scope,
                    metrics: vec![metric],
                }],
            }],
        }
    }

    #[test]
    fn maps_like_go() {
        let sum = |temporality, monotonic, values: &[f64]| OtlpMetric {
            name: "m".into(),
            gauge: None,
            sum: Some(Points {
                data_points: values.iter().map(|v| point(*v, &[])).collect(),
                aggregation_temporality: temporality,
                is_monotonic: monotonic,
            }),
        };
        let gauge = OtlpMetric {
            name: "m".into(),
            gauge: Some(Points {
                data_points: vec![point(3.0, &[("k", "v")])],
                ..Default::default()
            }),
            sum: None,
        };
        // (metric, scope, expected (value, tags) per output)
        let na = "instrumentation_scope:n/a,instrumentation_scope_version:n/a";
        let cases: Vec<(OtlpMetric, Option<Scope>, Vec<(MetricValue, String)>)> = vec![
            (
                gauge.clone(),
                None,
                vec![(MetricValue::gauge(3.0), format!("{na},k:v"))],
            ),
            (
                gauge,
                Some(Scope {
                    name: "lib".into(),
                    version: "1.2".into(),
                }),
                vec![(
                    MetricValue::gauge(3.0),
                    "instrumentation_scope:lib,instrumentation_scope_version:1.2,k:v".into(),
                )],
            ),
            (
                sum(1, true, &[2.0, 5.0]),
                None,
                vec![
                    (MetricValue::count(2.0), na.into()),
                    (MetricValue::count(5.0), na.into()),
                ],
            ),
            (
                sum(2, true, &[2.0, 5.0, 4.0, 6.0]),
                None,
                vec![
                    (MetricValue::count(3.0), na.into()),
                    (MetricValue::count(2.0), na.into()),
                ],
            ),
            (
                sum(2, false, &[2.0]),
                None,
                vec![(MetricValue::gauge(2.0), na.into())],
            ),
            (
                OtlpMetric {
                    name: "h".into(),
                    gauge: None,
                    sum: None,
                },
                None,
                vec![],
            ),
        ];
        for (metric, scope, want) in cases {
            let name = metric.name.clone();
            let got: Vec<(String, String)> = map(&request(metric, scope), &mut HashMap::new())
                .into_iter()
                .map(|m| {
                    let tags = m.tags.map(|t| t.to_strings().join(",")).unwrap_or_default();
                    (format!("{:?}", m.value), tags)
                })
                .collect();
            let want: Vec<(String, String)> = want
                .into_iter()
                .map(|(v, t)| (format!("{v:?}"), t))
                .collect();
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn reads_otlp_json() {
        let body = r#"{"resourceMetrics":[{"resource":{"attributes":[]},"scopeMetrics":[{"metrics":
            [{"name":"parity.otlp","gauge":{"dataPoints":[{"asDouble":3,"timeUnixNano":"1700000000000000000",
            "attributes":[{"key":"k","value":{"intValue":"7"}}]}]}},
             {"name":"s","sum":{"aggregationTemporality":1,"isMonotonic":true,"dataPoints":[{"asInt":"4"}]}}]}]}]}"#;
        let got = from_json(&serde_json::from_str(body).unwrap());
        let metrics = &got.resource_metrics[0].scope_metrics[0].metrics;
        let p = &metrics[0].gauge.as_ref().unwrap().data_points[0];
        assert_eq!(
            (p.as_double, p.time_unix_nano),
            (Some(3.0), 1_700_000_000_000_000_000)
        );
        assert_eq!(tag(&p.attributes[0]), "k:7");
        let s = metrics[1].sum.as_ref().unwrap();
        assert_eq!(
            (
                s.aggregation_temporality,
                s.is_monotonic,
                s.data_points[0].as_int
            ),
            (1, true, Some(4))
        );
    }
}
