//! `TlsOptions` must reach the TLS config in both builds. In the FIPS build reqwest ignores
//! its own `add_root_certificate` and `danger_accept_invalid_certs`, so only the options
//! passed to the adapter take effect.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use datadog_fips::reqwest_adapter::{
    CertificateDer, TlsOptions, create_reqwest_client_builder_with_tls,
};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{PrivateKeyDer, pem::PemObject as _};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// A `localhost` leaf signed by a private test CA, both ECDSA P-256 and valid until 2126.
const CA_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBnzCCAUWgAwIBAgIUf5l+dmNjL/xU10EM0qk4Iseh3nQwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRQm90dGxlY2FwIFRlc3QgQ0EwIBcNMjYwNjI1MTgzNjMwWhgP
MjEyNjA2MDExODM2MzBaMBwxGjAYBgNVBAMMEUJvdHRsZWNhcCBUZXN0IENBMFkw
EwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEK9O0WnLz1pRAD3RZzYzsCf8vEieLLwnV
D8RNYJBaEBZBJbE+4snr+0vhVm2mGtIojZTJ0bc5Z98JHpZ57LBpwqNjMGEwHQYD
VR0OBBYEFJtZHbWEv1FI0KacM/4ctJkUuMg2MB8GA1UdIwQYMBaAFJtZHbWEv1FI
0KacM/4ctJkUuMg2MA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMAoG
CCqGSM49BAMCA0gAMEUCIQDFLc+zjel9LGmytihROgErrPc6WDxmziypva+k2cSN
CAIgYb1nsDag2/bwlzf4OOcYvqU9xNRdXMarkRxn4o5rPR4=
-----END CERTIFICATE-----
";

const SERVER_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBvTCCAWSgAwIBAgIUOkYng/RZxQcYlMY5I+RAXzR7dSkwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRQm90dGxlY2FwIFRlc3QgQ0EwIBcNMjYwNjI1MTgzNjMwWhgP
MjEyNjA2MDExODM2MzBaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqGSM49
AgEGCCqGSM49AwEHA0IABOuKun0roY5MAEOgA3NNebQa9l56HVsNFwGJ4a5chM2T
s+vToAoyflPMZfxuS6PUv2WHrahmUH5WZKr0XaT/RIijgYkwgYYwCQYDVR0TBAIw
ADAOBgNVHQ8BAf8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwFAYDVR0RBA0w
C4IJbG9jYWxob3N0MB0GA1UdDgQWBBTcqKduDXHEOeUXAL6fqwAYl50VVTAfBgNV
HSMEGDAWgBSbWR21hL9RSNCmnDP+HLSZFLjINjAKBggqhkjOPQQDAgNHADBEAiAT
nwOMjOwnQoeLvZgHhNqrzlVGNqnT4FPudJTgTKrAAAIgVMw8wqk70JXLm4pEdN8/
oMUo5j7nV6S8Hd02b5hW5pM=
-----END CERTIFICATE-----
";

const SERVER_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgkflx4lEcI8Fafj8E
EgBejgnIKCAkaQXo+p0h3a6IsQOhRANCAATrirp9K6GOTABDoANzTXm0GvZeeh1b
DRcBieGuXITNk7Pr06AKMn5TzGX8bkuj1L9lh62oZlB+VmSq9F2k/0SI
-----END PRIVATE KEY-----
";

fn provider() -> CryptoProvider {
    #[cfg(feature = "fips")]
    let provider = rustls::crypto::default_fips_provider();
    #[cfg(not(feature = "fips"))]
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    provider
}

/// Starts an HTTPS server for `localhost` and returns its port. Every request gets `200 OK`.
async fn spawn_server() -> u16 {
    let certs = CertificateDer::pem_slice_iter(SERVER_CERT_PEM.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("server cert");
    let key = PrivateKeyDer::from_pem_slice(SERVER_KEY_PEM.as_bytes()).expect("server key");
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = tls
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    port
}

/// Finds the rustls error behind a reqwest error. `io::Error::source()` skips the error it
/// wraps, so step into it with `get_ref()`.
fn rustls_error<'a>(err: &'a (dyn Error + 'static)) -> Option<&'a rustls::Error> {
    let mut current = Some(err);
    while let Some(e) = current {
        if let Some(rustls_err) = e.downcast_ref::<rustls::Error>() {
            return Some(rustls_err);
        }
        current = match e.downcast_ref::<std::io::Error>() {
            Some(io_err) => io_err
                .get_ref()
                .map(|inner| inner as &(dyn Error + 'static)),
            None => e.source(),
        };
    }
    None
}

#[tokio::test]
async fn tls_options_reach_the_tls_config() {
    // The FIPS adapter reads the process-default provider.
    let _ = provider().install_default();
    let port = spawn_server().await;
    let ca = CertificateDer::from_pem_slice(CA_PEM.as_bytes()).expect("ca cert");

    let mut with_ca = TlsOptions::default();
    with_ca.extra_root_certs = vec![ca];
    let mut skip_validation = TlsOptions::default();
    skip_validation.danger_accept_invalid_certs = true;

    // The expected rustls error, matched on its Debug form so that both the plain and the
    // `...Context` variants of a certificate error count. `None` means the request succeeds.
    for (name, options, host, expected_error) in [
        (
            "platform roots only",
            TlsOptions::default(),
            "localhost",
            Some("UnknownIssuer"),
        ),
        ("private CA added", with_ca.clone(), "localhost", None),
        // The certificate's only SAN is `localhost`, so the CA path must still check names.
        (
            "private CA, wrong host",
            with_ca,
            "127.0.0.1",
            Some("NotValidForName"),
        ),
        ("validation skipped", skip_validation, "localhost", None),
    ] {
        let client = create_reqwest_client_builder_with_tls(&options)
            .expect("builder")
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client");
        let result = client.get(format!("https://{host}:{port}/")).send().await;
        match (expected_error, &result) {
            (None, Ok(_)) => {}
            (Some(expected), Err(err)) => {
                let rustls_err = rustls_error(err).unwrap_or_else(|| panic!("{name}: {err:?}"));
                assert!(
                    format!("{rustls_err:?}").contains(expected),
                    "{name}: expected {expected}, got {rustls_err:?}"
                );
            }
            _ => panic!("{name}: expected {expected_error:?}, got {result:?}"),
        }
    }
}
