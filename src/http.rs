//! HTTP client configuration shared by the direct connection and the tunnel.

use anyhow::Result;
use rustls::ClientConfig;
use rustls::crypto::{CryptoProvider, ring};
use serde::{Serialize, Serializer};
use std::sync::Arc;
use std::time::Duration;

const USER_AGENT: &str = concat!("sonzeira/", env!("CARGO_PKG_VERSION"));

/// Responses can remain open through playback pauses, so there is no overall
/// deadline here. Metadata requests set their own, and audio times each read.
pub fn builder() -> Result<reqwest::ClientBuilder> {
    Ok(reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .use_preconfigured_tls(tls()?))
}

pub fn client() -> Result<reqwest::Client> {
    Ok(builder()?.build()?)
}

/// Finds nobody to talk to, so that tests of the UI do not bother any service.
#[cfg(test)]
pub(crate) fn nowhere() -> Result<reqwest::Client> {
    let closed = reqwest::Proxy::all("http://127.0.0.1:9")?;
    Ok(builder()?.proxy(closed).build()?)
}

/// JSON with a text under each of these names.
pub(crate) struct Names<'a>(pub &'a [(&'a str, &'a str)]);

impl Serialize for Names<'_> {
    fn serialize<S: Serializer>(&self, json: S) -> Result<S::Ok, S::Error> {
        json.collect_map(self.0.iter().copied())
    }
}

/// What encrypts all connections. rustls prefers AWS-LC, which is ready for the
/// quantum computers of the future. That is a second large library in C, next to
/// this one, which the tunnel needs anyway.
#[expect(deprecated)]
pub(crate) fn provider() -> CryptoProvider {
    ring::default_provider()
}

/// The same handshake on every platform, so that a check on the PC says what
/// the phone gets.
pub(crate) fn tls() -> Result<ClientConfig> {
    let builder = ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()?;

    // The system verifier needs Java classes that the APK does not ship.
    #[cfg(target_os = "android")]
    let builder = {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots)
    };
    #[cfg(not(target_os = "android"))]
    let builder = rustls_platform_verifier::BuilderVerifierExt::with_platform_verifier(builder)?;

    Ok(builder.with_no_client_auth())
}
