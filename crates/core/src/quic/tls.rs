//! Quinn client/server TLS helpers using `ring` TLS 1.3 with system root CAs
//! by default and optional SHA-256 certificate pinning for local tests/overrides.

#[cfg(test)]
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use loopcast_proto::ALPN;
use parking_lot::Mutex;
use quinn::crypto::rustls::QuicClientConfig;
use quinn::{ClientConfig, TransportConfig, VarInt};
#[cfg(test)]
use quinn::{ServerConfig, crypto::rustls::QuicServerConfig};
#[cfg(test)]
use rcgen::{CertificateParams, KeyPair, SanType};
use ring::digest::{SHA256, digest};
use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
#[cfg(test)]
use rustls::pki_types::{PrivateKeyDer, pem::PemObject};

pub fn cert_sha256_hex(cert: &CertificateDer<'_>) -> String {
    let hash = digest(&SHA256, cert.as_ref());
    let mut out = String::with_capacity(hash.as_ref().len() * 2);
    for b in hash.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn normalize_sha256(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

#[derive(Debug)]
struct IntranetCertVerifier {
    expected_sha256: Option<String>,
    observed_sha256: Arc<Mutex<Option<String>>>,
}

impl ServerCertVerifier for IntranetCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let actual = cert_sha256_hex(end_entity);
        *self.observed_sha256.lock() = Some(actual.clone());
        if let Some(expected) = &self.expected_sha256
            && !expected.is_empty()
            && actual != *expected
        {
            return Err(rustls::Error::General(format!(
                "TLS 证书指纹不匹配（期望 {expected}，实际 {actual}）"
            )));
        }
        Ok(ServerCertVerified::assertion())
    }

    #[allow(deprecated)]
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    #[allow(deprecated)]
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    #[allow(deprecated)]
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub fn transport_config() -> Result<Arc<TransportConfig>> {
    let mut transport = TransportConfig::default();
    transport.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    transport.max_idle_timeout(Some(Duration::from_secs(15).try_into()?));
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.initial_mtu(1200);
    let mut discovery = quinn::MtuDiscoveryConfig::default();
    discovery.upper_bound(1320);
    transport.mtu_discovery_config(Some(discovery));
    transport.max_concurrent_uni_streams(VarInt::from_u32(256));
    transport.max_concurrent_bidi_streams(VarInt::from_u32(16));
    transport.datagram_receive_buffer_size(Some(512 * 1024));
    transport.datagram_send_buffer_size(512 * 1024);
    Ok(Arc::new(transport))
}

/// Builds a QUIC TLS 1.3 client configuration.
///
/// By default (`expected_sha256` is `None` or empty), verifies server certificates against
/// the operating system's trusted root CA store (e.g. Let's Encrypt on Windows).
/// When an explicit SHA-256 hex fingerprint is supplied (used by local tests or manual
/// overrides), pins the leaf certificate to that digest.
#[allow(deprecated)]
pub fn build_client_config(expected_sha256: Option<&str>) -> Result<(ClientConfig, Arc<Mutex<Option<String>>>)> {
    let observed = Arc::new(Mutex::new(None));
    let expected = expected_sha256.map(normalize_sha256).filter(|s| !s.is_empty());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("configure QUIC client TLS 1.3")?;

    let mut tls = if let Some(pin) = expected {
        let verifier = Arc::new(IntranetCertVerifier {
            expected_sha256: Some(pin),
            observed_sha256: observed.clone(),
        });
        builder
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth()
    } else {
        let native = rustls_native_certs::load_native_certs();
        let mut roots = rustls::RootCertStore::empty();
        let (added, _) = roots.add_parsable_certificates(native.certs);
        if added == 0 {
            let reason = native
                .errors
                .into_iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("; ");
            anyhow::bail!("无法加载系统受信任根证书（{reason}）");
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    };

    tls.alpn_protocols = vec![ALPN.to_vec()];
    let quic_tls = QuicClientConfig::try_from(tls).context("build QUIC client TLS config")?;
    let mut cfg = ClientConfig::new(Arc::new(quic_tls));
    cfg.transport_config(transport_config()?);
    Ok((cfg, observed))
}

#[cfg(test)]
#[allow(deprecated)]
pub fn generate_ephemeral_server_config(listen_ip: IpAddr) -> Result<(ServerConfig, String)> {
    let mut params = CertificateParams::new(vec!["localhost".to_string(), "loopcast".to_string()])?;
    if !listen_ip.is_unspecified() {
        params.subject_alt_names.push(SanType::IpAddress(listen_ip));
    }
    params
        .subject_alt_names
        .push(SanType::IpAddress(IpAddr::from([127, 0, 0, 1])));
    let key_pair = KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;
    let cert_der = cert.der().clone();
    let sha256 = cert_sha256_hex(&cert_der);
    let key_pem = key_pair.serialize_pem();
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let quic_tls = QuicServerConfig::try_from(tls)?;
    let mut cfg = ServerConfig::with_crypto(Arc::new(quic_tls));
    cfg.transport_config(transport_config()?);
    Ok((cfg, sha256))
}
