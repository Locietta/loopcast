//! Join tokens from a LiveKit Meet deployment (`/api/connection-details`).

use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionDetails {
    pub server_url: String,
    pub room_name: String,
    pub participant_token: String,
    pub participant_name: String,
}

/// `meet_url` is the Meet site, e.g. `https://meet.example.com`.
pub async fn fetch(meet_url: &str, room: &str, name: &str) -> Result<ConnectionDetails> {
    let url = format!("{}/api/connection-details", meet_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;
    client
        .get(&url)
        .query(&[("roomName", room), ("participantName", name)])
        .send()
        .await
        .with_context(|| format!("requesting {url}"))?
        .error_for_status()?
        .json()
        .await
        .context("parsing connection details")
}
