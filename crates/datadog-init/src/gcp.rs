// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The GCP metadata server lookup for Cloud Run (Go's `GetMetaData`, cloudrun.go): three GETs
//! in parallel with `Metadata-Flavor: Google`, 300 ms each, 1.8 s for the whole lookup. A failed
//! or non-200 lookup gives no value; nothing is fatal.

use std::time::Duration;

use datadog_fips::reqwest_adapter::create_reqwest_client_builder;
use tracing::{info, warn};

/// Go's fixed `defaultBaseURL`.
pub const BASE_URL: &str = "http://metadata.google.internal/computeMetadata/v1";
const TIMEOUT: Duration = Duration::from_millis(300);

/// The metadata values, lowercased; `None` when the lookup failed or was empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcpMetadata {
    pub container_id: Option<String>,
    pub location: Option<String>,
    pub project_id: Option<String>,
}

/// Fetches the instance ID, region and project ID from the metadata server at `base`.
pub async fn fetch(base: &str) -> GcpMetadata {
    let client =
        match create_reqwest_client_builder().and_then(|b| Ok(b.timeout(TIMEOUT).build()?)) {
            Ok(c) => c,
            Err(e) => {
                warn!("unable to build the metadata client: {e}");
                return GcpMetadata::default();
            }
        };
    let get = |path: &'static str| {
        let client = client.clone();
        let url = format!("{base}{path}");
        async move { single(&client, &url).await }
    };
    let lookup = async {
        let (id, region, project) = tokio::join!(
            get("/instance/id"),
            get("/instance/region"),
            get("/project/project-id")
        );
        GcpMetadata {
            container_id: id,
            location: region.and_then(|r| region_name(&r)),
            project_id: project,
        }
    };
    match tokio::time::timeout(TIMEOUT * 6, lookup).await {
        Ok(m) => m,
        Err(_) => {
            warn!("timed out while fetching GCP compute metadata");
            GcpMetadata::default()
        }
    }
}

async fn single(client: &reqwest::Client, url: &str) -> Option<String> {
    let res = match client
        .get(url)
        .header("Metadata-Flavor", "Google")
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => {
            info!("unable to get the requested metadata");
            return None;
        }
    };
    if res.status() != reqwest::StatusCode::OK {
        info!(
            "metadata request failed with HTTP status {}",
            res.status().as_u16()
        );
        return None;
    }
    let body = res.text().await.ok()?.to_lowercase();
    (!body.is_empty()).then_some(body)
}

/// Go's `getRegion`: the last `/` segment (`projects/1/regions/us-central1` → `us-central1`).
fn region_name(value: &str) -> Option<String> {
    let last = value.rsplit('/').next().unwrap_or_default();
    (!last.is_empty()).then(|| last.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn region_name_cases() {
        let cases = [
            ("projects/123/regions/us-central1", Some("us-central1")),
            ("us-east1", Some("us-east1")),
            ("projects/123/regions/", None),
            ("", None),
        ];
        for (value, want) in cases {
            assert_eq!(region_name(value).as_deref(), want, "{value:?}");
        }
    }

    /// A metadata server that answers each path with (delay ms, status, body); 403 without the
    /// `Metadata-Flavor: Google` header.
    async fn server(answers: &'static [(&'static str, u64, u16, &'static str)]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_string();
                    let (delay, mut status, body) = answers
                        .iter()
                        .find(|(p, ..)| path.ends_with(p))
                        .map(|(_, d, s, b)| (*d, *s, *b))
                        .unwrap_or((0, 404, ""));
                    if !req.to_lowercase().contains("metadata-flavor: google") {
                        status = 403;
                    }
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    let res = format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(res.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/computeMetadata/v1")
    }

    #[tokio::test]
    async fn fetch_lowercases_and_drops_failures() {
        let base = server(&[
            ("/instance/id", 0, 200, "Instance-ABC"),
            ("/instance/region", 0, 200, "projects/1/regions/US-East1"),
            ("/project/project-id", 0, 200, "My-Project"),
        ])
        .await;
        let want = GcpMetadata {
            container_id: Some("instance-abc".to_string()),
            location: Some("us-east1".to_string()),
            project_id: Some("my-project".to_string()),
        };
        assert_eq!(fetch(&base).await, want);

        // Too slow (past 300 ms), a 404 and a 500: only the project ID is left.
        let base = server(&[
            ("/instance/id", 1000, 200, "late"),
            ("/instance/region", 0, 404, ""),
            ("/project/project-id", 0, 200, "p"),
        ])
        .await;
        let want = GcpMetadata {
            project_id: Some("p".to_string()),
            ..GcpMetadata::default()
        };
        assert_eq!(fetch(&base).await, want);
    }
}
