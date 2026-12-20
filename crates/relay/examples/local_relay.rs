//! A loopback-only relay for testing new protocol features with two dev clients.
use loopcast_relay::server::{RelayConfig, RelayServer};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let relay = RelayServer::start(RelayConfig {
        listen: "127.0.0.1:0".parse()?,
        health_listen: None,
        state_dir: dir.path().to_owned(),
        cert: None,
        key: None,
    })
    .await?;
    println!("relay_addr = \"{}\"", relay.local_addr());
    println!("relay_cert_sha256 = \"{}\"", relay.cert_sha256());
    if let Some(marker) = std::env::args_os().nth(1) {
        while std::path::Path::new(&marker).exists() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    } else {
        tokio::signal::ctrl_c().await?;
    }
    relay.close();
    Ok(())
}
