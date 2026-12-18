//! Self-signed TLS certificate persistence and Quinn server configuration.

use std::fs;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use loopcast_proto::ALPN;
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{ServerConfig, TransportConfig, VarInt};
use rcgen::{CertificateParams, KeyPair, SanType};
use ring::digest::{SHA256, digest};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

pub struct ServerIdentity {
    pub cert_chain: Vec<CertificateDer<'static>>,
    pub key: PrivateKeyDer<'static>,
    pub sha256_hex: String,
}

/// Loads TLS cert/key from explicit paths or loads/generates a persistent
/// self-signed certificate inside `state_dir`.
pub fn load_or_generate_identity(
    state_dir: &Path,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
    listen_ip: IpAddr,
) -> Result<ServerIdentity> {
    let (cert_file, key_file, allow_generate) = match (cert_path, key_path) {
        (Some(c), Some(k)) => (c.to_path_buf(), k.to_path_buf(), false),
        (Some(_), None) | (None, Some(_)) => anyhow::bail!("--cert and --key must be provided together"),
        (None, None) => (state_dir.join("cert.pem"), state_dir.join("key.pem"), true),
    };

    if cert_file.is_file() && key_file.is_file() {
        return load_pem(&cert_file, &key_file);
    }
    if !allow_generate {
        anyhow::bail!(
            "missing TLS cert or key ({}, {})",
            cert_file.display(),
            key_file.display()
        );
    }

    fs::create_dir_all(state_dir).with_context(|| format!("create state dir {}", state_dir.display()))?;
    let mut params = CertificateParams::new(vec!["localhost".to_string(), "loopcast-relay".to_string()])
        .context("create certificate params")?;
    if !listen_ip.is_unspecified() {
        params.subject_alt_names.push(SanType::IpAddress(listen_ip));
    }
    params
        .subject_alt_names
        .push(SanType::IpAddress(IpAddr::from([127, 0, 0, 1])));

    let key_pair = KeyPair::generate().context("generate ECDSA key pair")?;
    let cert = params.self_signed(&key_pair).context("self-sign certificate")?;

    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    fs::write(&cert_file, &cert_pem).with_context(|| format!("write {}", cert_file.display()))?;
    fs::write(&key_file, &key_pem).with_context(|| format!("write {}", key_file.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600));
    }

    let cert_der = cert.der().clone();
    let sha256_hex = cert_sha256_hex(&cert_der);
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).context("parse generated private key")?;
    Ok(ServerIdentity {
        cert_chain: vec![cert_der],
        key,
        sha256_hex,
    })
}

fn load_pem(cert_file: &Path, key_file: &Path) -> Result<ServerIdentity> {
    let cert_bytes = fs::read(cert_file).with_context(|| format!("read {}", cert_file.display()))?;
    let key_bytes = fs::read(key_file).with_context(|| format!("read {}", key_file.display()))?;
    let cert_chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_bytes)
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("parse PEM certificates")?;
    let first = cert_chain.first().context("certificate PEM contains no certificates")?;
    let sha256_hex = cert_sha256_hex(first);
    let key = PrivateKeyDer::from_pem_slice(&key_bytes).context("parse PEM private key")?;
    Ok(ServerIdentity {
        cert_chain,
        key,
        sha256_hex,
    })
}

pub fn cert_sha256_hex(cert: &CertificateDer<'_>) -> String {
    let hash = digest(&SHA256, cert.as_ref());
    let mut out = String::with_capacity(hash.as_ref().len() * 2);
    for b in hash.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[allow(deprecated)]
pub fn build_server_config(identity: ServerIdentity) -> Result<ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("configure TLS 1.3")?
        .with_no_client_auth()
        .with_single_cert(identity.cert_chain, identity.key)
        .context("configure server certificate")?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.max_early_data_size = 0;

    let quic_tls = QuicServerConfig::try_from(tls).context("build QUIC TLS config")?;
    let mut server_config = ServerConfig::with_crypto(Arc::new(quic_tls));

    let mut transport = TransportConfig::default();
    transport.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    transport.max_idle_timeout(Some(Duration::from_secs(15).try_into()?));
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    // EasyTier virtual interface MTU is 1360; start at 1200 and allow probing up to 1320.
    transport.initial_mtu(1200);
    let mut discovery = quinn::MtuDiscoveryConfig::default();
    discovery.upper_bound(1320);
    transport.mtu_discovery_config(Some(discovery));
    transport.max_concurrent_uni_streams(VarInt::from_u32(256));
    transport.max_concurrent_bidi_streams(VarInt::from_u32(16));
    transport.datagram_receive_buffer_size(Some(512 * 1024));
    transport.datagram_send_buffer_size(512 * 1024);
    server_config.transport_config(Arc::new(transport));
    Ok(server_config)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unpaired_cert_or_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = Some(dir.path());
        for (cert, key) in [(path, None), (None, path)] {
            let err = load_or_generate_identity(dir.path(), cert, key, [127, 0, 0, 1].into())
                .err()
                .unwrap();
            assert!(err.to_string().contains("--cert and --key"));
        }
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }
}
