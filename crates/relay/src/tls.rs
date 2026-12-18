//! Self-signed TLS certificate persistence and Quinn server configuration.

use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use log::info;
use loopcast_proto::ALPN;
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{Endpoint, EndpointConfig, ServerConfig, TransportConfig, VarInt};
use rcgen::{CertificateParams, KeyPair, SanType};
use ring::digest::{SHA256, digest};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use socket2::{Domain, Protocol, Socket, Type};

/// Preferred OS UDP socket buffer fallback ladder for the multiplexed relay socket.
const SERVER_UDP_BUF_LADDER: &[usize] = &[
    8 * 1024 * 1024,
    4 * 1024 * 1024,
    2 * 1024 * 1024,
    1024 * 1024,
    512 * 1024,
];

/// Binds a QUIC relay server endpoint with tuned OS UDP send/receive buffers.
/// Logs the actual OS-granted buffer sizes (Linux silently clamps to `rmem_max`/`wmem_max`).
pub fn bind_server_endpoint(server_config: ServerConfig, listen: SocketAddr) -> Result<Endpoint> {
    let socket = Socket::new(Domain::for_address(listen), Type::DGRAM, Some(Protocol::UDP))
        .with_context(|| format!("create relay UDP socket for {listen}"))?;
    socket
        .set_nonblocking(true)
        .context("set relay UDP socket nonblocking")?;
    for &size in SERVER_UDP_BUF_LADDER {
        if socket.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
    for &size in SERVER_UDP_BUF_LADDER {
        if socket.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    socket
        .bind(&listen.into())
        .with_context(|| format!("bind relay UDP socket {listen}"))?;
    let actual_snd = socket.send_buffer_size().unwrap_or(0);
    let actual_rcv = socket.recv_buffer_size().unwrap_or(0);
    let std_socket: std::net::UdpSocket = socket.into();
    let local = std_socket.local_addr().unwrap_or(listen);
    info!(
        "loopcast-relay UDP socket on {} (SO_SNDBUF={} KiB, SO_RCVBUF={} KiB)",
        local,
        actual_snd / 1024,
        actual_rcv / 1024
    );
    let runtime = quinn::default_runtime().context("no async runtime found for QUIC relay endpoint")?;
    Endpoint::new(EndpointConfig::default(), Some(server_config), std_socket, runtime)
        .with_context(|| format!("create QUIC server endpoint on {listen}"))
}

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
    transport.congestion_controller_factory(Arc::new(loopcast_proto::bbr::DeliveryBbrConfig::default()));
    // EasyTier intranet RTT is typically 15–40 ms; 30 ms avoids Quinn's 333 ms
    // default stalling early pacing and loss recovery by ~10x.
    transport.initial_rtt(Duration::from_millis(30));
    // Size flow-control windows for 80–100 Mbps @ 25–40 ms RTT (~0.4–0.5 MiB BDP)
    // with ~3x headroom for IDR bursts + 2-RTT recovery, while keeping send-buffer
    // memory bounded well below Quinn's 10 MB default.
    transport.stream_receive_window(VarInt::from_u32(1_536 * 1024));
    transport.receive_window(VarInt::from_u32(6 * 1024 * 1024));
    transport.send_window(2_560 * 1024);
    // DeliveryBbr measures full-round delivery rate, so batching ACKs every
    // 5 packets cuts reverse-path ACK overhead by ~2.5x while keeping 5 ms tail
    // ACK latency and fast reorder detection.
    let mut ack_freq = quinn::AckFrequencyConfig::default();
    ack_freq
        .ack_eliciting_threshold(VarInt::from_u32(4))
        .max_ack_delay(Some(Duration::from_millis(5)))
        .reordering_threshold(VarInt::from_u32(3));
    transport.ack_frequency_config(Some(ack_freq));
    transport.enable_segmentation_offload(true);
    transport.max_idle_timeout(Some(Duration::from_secs(15).try_into()?));
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    // EasyTier virtual interface MTU is 1360; cap QUIC payload to 1312
    // (1360 - 40 B IPv6 - 8 B UDP) so neither IPv4 nor IPv6 fragments.
    transport.initial_mtu(1200);
    let mut discovery = quinn::MtuDiscoveryConfig::default();
    discovery.upper_bound(1312);
    transport.mtu_discovery_config(Some(discovery));
    transport.max_concurrent_uni_streams(VarInt::from_u32(256));
    transport.max_concurrent_bidi_streams(VarInt::from_u32(16));
    transport.datagram_receive_buffer_size(Some(1024 * 1024));
    transport.datagram_send_buffer_size(1024 * 1024);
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

    #[tokio::test]
    async fn bind_server_endpoint_succeeds_on_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let id = load_or_generate_identity(dir.path(), None, None, [127, 0, 0, 1].into()).unwrap();
        let cfg = build_server_config(id).unwrap();
        let ep = bind_server_endpoint(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        assert!(ep.local_addr().unwrap().is_ipv4());
        ep.close(VarInt::from_u32(0), b"test");
    }
}
