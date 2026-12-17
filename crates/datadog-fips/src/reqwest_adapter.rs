use reqwest::ClientBuilder;
pub use rustls::pki_types::CertificateDer;
use std::error::Error;
#[cfg(feature = "fips")]
use std::sync::Arc;
#[cfg(feature = "fips")]
use tracing::debug;

/// TLS settings that a caller adds on top of the platform's root certificates.
/// Start from `TlsOptions::default()` and set fields on it.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct TlsOptions {
    /// Extra CA certificates to trust, for example the CA of a TLS-inspecting proxy.
    pub extra_root_certs: Vec<CertificateDer<'static>>,
    /// Turns off server authentication in both builds. The FIPS build still rejects a
    /// certificate that is not X.509 v3 or whose key has no FIPS-approved signature scheme.
    pub danger_accept_invalid_certs: bool,
}

/// Creates a reqwest client builder with TLS configuration and default [`TlsOptions`].
pub fn create_reqwest_client_builder() -> Result<ClientBuilder, Box<dyn Error>> {
    create_reqwest_client_builder_with_tls(&TlsOptions::default()).map_err(|e| e as Box<dyn Error>)
}

/// Creates a reqwest client builder with reqwest's default rustls TLS implementation.
/// Set TLS options here, not on the returned builder (see the crate README).
#[cfg(not(feature = "fips"))]
// This is the one place that may call reqwest::Client::builder() and its TLS setters.
#[allow(clippy::disallowed_methods)]
pub fn create_reqwest_client_builder_with_tls(
    options: &TlsOptions,
) -> Result<ClientBuilder, Box<dyn Error + Send + Sync>> {
    let mut builder = reqwest::Client::builder()
        .use_rustls_tls()
        .danger_accept_invalid_certs(options.danger_accept_invalid_certs);
    for cert in &options.extra_root_certs {
        builder = builder.add_root_certificate(reqwest::Certificate::from_der(cert.as_ref())?);
    }
    Ok(builder)
}

/// Creates a reqwest client builder with FIPS-compliant TLS configuration.
/// This version loads native root certificates and checks that the provider and the
/// final config report FIPS mode. `config.fips()` does not cover the certificate verifier;
/// `AcceptAnyServerCert` stays within FIPS algorithms because it only uses this provider's.
/// Set TLS options here, not on the returned builder (see the crate README).
#[cfg(feature = "fips")]
pub fn create_reqwest_client_builder_with_tls(
    options: &TlsOptions,
) -> Result<ClientBuilder, Box<dyn Error + Send + Sync>> {
    // Get the runtime crypto provider that should have been configured at the start of the
    // application using something like rustls::crypto::default_fips_provider().install_default()
    let provider =
        rustls::crypto::CryptoProvider::get_default().ok_or("No crypto provider configured")?;

    if !provider.fips() {
        return Err("Crypto provider is not FIPS-compliant".into());
    }

    let mut root_cert_store = rustls::RootCertStore::empty();
    let native_certs = rustls_native_certs::load_native_certs();
    for cert in native_certs.certs {
        if let Err(err) = root_cert_store.add(cert) {
            debug!("Failed to parse certificate: {:?}", err);
        }
    }
    for cert in &options.extra_root_certs {
        root_cert_store.add(cert.clone())?;
    }
    if root_cert_store.is_empty() && !options.danger_accept_invalid_certs {
        return Err("No valid certificates found in native root store".into());
    }

    // FIPS typically requires TLS 1.2 or higher
    let versions = rustls::ALL_VERSIONS.to_vec();
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&versions)
        .map_err(|_| "Failed to set protocol versions")?;
    let config = if options.danger_accept_invalid_certs {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert(provider.clone())))
            .with_no_client_auth()
    } else {
        builder
            .with_root_certificates(root_cert_store)
            .with_no_client_auth()
    };

    if !config.fips() {
        return Err("The final TLS configuration does not report FIPS mode".into());
    }
    debug!("Client builder is configured with FIPS.");

    // This is the one place that it is okay to call reqwest::Client::builder().
    #[allow(clippy::disallowed_methods)]
    Ok(reqwest::Client::builder().use_preconfigured_tls(config))
}

/// Skips certificate validation, but still checks handshake signatures with the FIPS provider.
/// That check parses the certificate, so it rejects X.509 v1 and keys the provider can't verify.
/// Use only the wrapped provider's algorithms here: `config.fips()` does not check this verifier.
#[cfg(feature = "fips")]
#[derive(Debug)]
struct AcceptAnyServerCert(Arc<rustls::crypto::CryptoProvider>);

#[cfg(feature = "fips")]
impl rustls::client::danger::ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
