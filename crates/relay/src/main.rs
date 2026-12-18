use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use log::info;
use loopcast_relay::server::{RelayConfig, RelayServer};

#[derive(Debug, Parser)]
#[command(
    name = "loopcast-relay",
    about = "Headless zero-transcode QUIC media relay for loopcast"
)]
struct Args {
    /// QUIC UDP listen address (e.g. 172.27.73.6:7885 on EasyTier et0).
    #[arg(long, env = "LOOPCAST_RELAY_LISTEN", default_value = "127.0.0.1:7885")]
    listen: SocketAddr,

    /// Local HTTP /healthz listen address.
    #[arg(long, env = "LOOPCAST_RELAY_HEALTH_LISTEN", default_value = "127.0.0.1:7886")]
    health_listen: SocketAddr,

    /// Persistent state directory for auto-generated TLS cert and key.
    #[arg(long, env = "LOOPCAST_RELAY_STATE_DIR", default_value = ".")]
    state_dir: PathBuf,

    /// Optional explicit PEM certificate path (must be paired with --key).
    #[arg(long, env = "LOOPCAST_RELAY_CERT")]
    cert: Option<PathBuf>,

    /// Optional explicit PEM private key path (must be paired with --cert).
    #[arg(long, env = "LOOPCAST_RELAY_KEY")]
    key: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();

    let server = RelayServer::start(RelayConfig {
        listen: args.listen,
        health_listen: Some(args.health_listen),
        state_dir: args.state_dir,
        cert: args.cert,
        key: args.key,
    })
    .await?;

    shutdown_signal().await;
    info!("loopcast-relay shutting down");
    server.close();
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
