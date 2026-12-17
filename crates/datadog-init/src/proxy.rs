// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The Agent's proxy settings (`proxy.http`, `proxy.https`, `proxy.no_proxy`) for outgoing
//! requests. Go reads them before building the metrics forwarder, so metrics, logs and
//! metadata all go through the proxy.

use reqwest::{ClientBuilder, NoProxy, Proxy};

/// `DD_PROXY_NO_PROXY` is a list split on whitespace; reqwest wants commas.
fn no_proxy(raw: Option<&str>) -> Option<NoProxy> {
    let list = raw?.split_whitespace().collect::<Vec<_>>().join(",");
    NoProxy::from_string(&list)
}

/// Adds the proxies from `DD_PROXY_HTTP` (for `http://` URLs) and `DD_PROXY_HTTPS` (for
/// `https://` URLs), skipping the hosts in `DD_PROXY_NO_PROXY`.
pub fn apply(
    mut client: ClientBuilder,
    get: &impl Fn(&str) -> Option<String>,
) -> Result<ClientBuilder, reqwest::Error> {
    let skip = no_proxy(get("DD_PROXY_NO_PROXY").as_deref());
    if let Some(url) = get("DD_PROXY_HTTP").filter(|p| !p.is_empty()) {
        client = client.proxy(Proxy::http(url)?.no_proxy(skip.clone()));
    }
    if let Some(url) = get("DD_PROXY_HTTPS").filter(|p| !p.is_empty()) {
        client = client.proxy(Proxy::https(url)?.no_proxy(skip));
    }
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use datadog_fips::reqwest_adapter::create_reqwest_client_builder;

    #[test]
    fn no_proxy_splits_on_whitespace() {
        assert!(no_proxy(None).is_none());
        assert!(no_proxy(Some("a.example b.example\tc.example")).is_some());
    }

    #[test]
    fn apply_accepts_each_setting() {
        let cases: [&[(&str, &str)]; 4] = [
            &[],
            &[("DD_PROXY_HTTP", "http://proxy:80")],
            &[("DD_PROXY_HTTPS", "http://proxy:80")],
            &[
                ("DD_PROXY_HTTP", "http://proxy:80"),
                ("DD_PROXY_NO_PROXY", "a.example b.example"),
            ],
        ];
        for env in cases {
            let get = |k: &str| {
                env.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            };
            assert!(
                apply(create_reqwest_client_builder().unwrap(), &get).is_ok(),
                "{env:?}"
            );
        }
    }
}
