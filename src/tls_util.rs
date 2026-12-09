use std::{net::IpAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use rustls::{
    ClientConfig, DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature},
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::TlsConnector;

#[derive(Debug)]
struct AcceptAnyCertVerifier {
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for AcceptAnyCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[allow(deprecated)]
pub(crate) fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub(crate) fn build_rustls_client_config(insecure: bool) -> Result<ClientConfig> {
    let provider = ring_provider();
    let algs = provider.signature_verification_algorithms;
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("Gagal menyiapkan versi protokol TLS.")?;

    if insecure {
        return Ok(builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyCertVerifier { algs }))
            .with_no_client_auth());
    }

    let mut root_store = RootCertStore::empty();
    let _ = root_store
        .add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());

    #[cfg(not(target_os = "android"))]
    {
        let native = rustls_native_certs::load_native_certs();
        if !native.certs.is_empty() {
            let _ = root_store.add_parsable_certificates(native.certs);
        }
    }

    Ok(builder
        .with_root_certificates(root_store)
        .with_no_client_auth())
}

pub(crate) fn build_tokio_tls_connector(insecure: bool) -> Result<TlsConnector> {
    Ok(TlsConnector::from(Arc::new(build_rustls_client_config(insecure)?)))
}

pub(crate) fn build_reqwest_client(
    insecure: bool,
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<reqwest::Client> {
    let tls_config = build_rustls_client_config(insecure)?;
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls_config)
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .build()
        .context("Gagal menginisialisasi HTTP client TLS.")
}

pub(crate) fn server_name_for_host(host: &str) -> Result<ServerName<'static>> {
    let trimmed = host
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host.trim());
    let without_zone = trimmed.split('%').next().unwrap_or(trimmed);
    if let Ok(ip) = without_zone.parse::<IpAddr>() {
        return Ok(ServerName::IpAddress(ip.into()));
    }
    ServerName::try_from(without_zone.to_string())
        .map_err(|_| anyhow::anyhow!("Nama host TLS tidak valid: {host}"))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rustls_pki_types::ServerName;

    use super::{build_reqwest_client, build_rustls_client_config, server_name_for_host};

    #[test]
    fn builds_verified_and_insecure_rustls_configs_and_reqwest_clients() {
        let verified = build_rustls_client_config(false).unwrap();
        let insecure = build_rustls_client_config(true).unwrap();
        assert!(verified.alpn_protocols.is_empty());
        assert!(insecure.alpn_protocols.is_empty());

        let _client_secure =
            build_reqwest_client(false, Duration::from_secs(5), Duration::from_secs(10)).unwrap();
        let _client_insecure =
            build_reqwest_client(true, Duration::from_secs(5), Duration::from_secs(10)).unwrap();
    }

    #[test]
    fn resolves_server_names_for_ips_and_domains() {
        assert!(matches!(
            server_name_for_host("192.168.1.20").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            server_name_for_host("[::1]").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            server_name_for_host("[fe80::1%eth0]").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            server_name_for_host("cloud.example.com").unwrap(),
            ServerName::DnsName(_)
        ));
        assert!(server_name_for_host("").is_err());
    }
}
