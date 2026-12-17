# Datadog FIPS for Serverless

Crate which provides utils to build FIPS compliant components.

To trust an extra CA or skip certificate validation, pass `TlsOptions` to
`create_reqwest_client_builder_with_tls`. The FIPS build hands reqwest a finished TLS config,
so reqwest ignores its own TLS setters on the returned builder, and the `use_*_tls` methods
replace that config entirely. The `clippy.toml` below disallows the backend switches and the
common setters. Others, such as `min_tls_version`, are also ignored in FIPS builds.

Please add the following to your `clippy.toml`:

```
disallowed-methods = [
  { path = "reqwest::Client::builder", reason = "prefer the FIPS-compatible adapter", replacement = "datadog_fips::reqwest_adapter::create_reqwest_client_builder" },
  { path = "reqwest::ClientBuilder::add_root_certificate", reason = "ignored in FIPS builds; use datadog_fips::reqwest_adapter::TlsOptions" },
  { path = "reqwest::ClientBuilder::danger_accept_invalid_certs", reason = "ignored in FIPS builds; use datadog_fips::reqwest_adapter::TlsOptions" },
  { path = "reqwest::ClientBuilder::danger_accept_invalid_hostnames", reason = "ignored in FIPS builds" },
  { path = "reqwest::ClientBuilder::use_rustls_tls", reason = "replaces the FIPS TLS config" },
  { path = "reqwest::ClientBuilder::use_preconfigured_tls", reason = "replaces the FIPS TLS config" },
  { path = "reqwest::ClientBuilder::use_native_tls", reason = "replaces the FIPS TLS config", allow-invalid = true },
]
```
