//! Length-delimited control messages. EasyTier carries the TCP connection.
//! An invitation is a random room key, never sent to the listening socket.
use anyhow::{Result, anyhow, ensure};
use ring::{
    aead, hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::net::SocketAddrV4;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::Presence;
use super::rtc::Description;

pub(super) type Secret = [u8; 32];

pub(super) fn random() -> Result<Secret> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow!("无法生成房间密钥"))?;
    Ok(bytes)
}

pub(super) fn invite(addr: SocketAddrV4, secret: &Secret) -> String {
    use std::fmt::Write;
    let mut url = format!("loopcast://{addr}/");
    for byte in secret {
        write!(url, "{byte:02x}").unwrap();
    }
    url
}

pub(super) fn parse(input: &str) -> Result<(SocketAddrV4, Secret)> {
    let (addr, hex) = input
        .strip_prefix("loopcast://")
        .and_then(|v| v.split_once('/'))
        .ok_or_else(|| anyhow!("邀请链接格式无效"))?;
    ensure!(
        hex.len() == 64 && hex.bytes().all(|c| c.is_ascii_hexdigit()),
        "邀请链接不完整"
    );
    let mut key = [0; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)?;
    }
    Ok((addr.parse().map_err(|_| anyhow!("邀请地址无效"))?, key))
}

#[derive(Serialize, Deserialize)]
pub(super) struct Hello {
    // Old clients reject every non-UDP candidate, so negotiate before offering TCP.
    #[serde(default)]
    pub ice_tcp: bool,
    pub port: u16,
    pub room: String,
    pub name: String,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Message {
    Members(Vec<SocketAddrV4>),
    Status(Presence),
    VoiceOffer(Description),
    VoiceAnswer(Description),
    Watch(u64),
    StopWatching,
    ScreenOffer(u64, Description),
    ScreenAnswer(u64, Description),
    ScreenFailed(u64),
    Chat(u64, String),
    Ack(u64),
    Ping,
}

pub(super) struct Cipher {
    key: aead::LessSafeKey,
    seq: u64,
}

const MAX: usize = 64 * 1024;

impl Cipher {
    fn derive(secret: &Secret, from: &Secret, to: &Secret) -> Result<Self> {
        let mut mac = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, secret));
        mac.update(b"loopcast/1");
        mac.update(from);
        mac.update(to);
        let key = aead::UnboundKey::new(&aead::CHACHA20_POLY1305, mac.sign().as_ref())
            .map_err(|_| anyhow!("初始化连接失败"))?;
        Ok(Self {
            key: aead::LessSafeKey::new(key),
            seq: 0,
        })
    }
    fn nonce(&mut self) -> Result<aead::Nonce> {
        self.seq = self.seq.checked_add(1).ok_or_else(|| anyhow!("连接已过期"))?;
        let mut n = [0; 12];
        n[4..].copy_from_slice(&self.seq.to_be_bytes());
        Ok(aead::Nonce::assume_unique_for_key(n))
    }
    pub async fn send(&mut self, w: &mut (impl AsyncWrite + Unpin), msg: &impl Serialize) -> Result<()> {
        let mut data = serde_json::to_vec(msg)?;
        let nonce = self.nonce()?;
        self.key
            .seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut data)
            .map_err(|_| anyhow!("发送失败"))?;
        ensure!(data.len() <= MAX, "消息过长");
        w.write_u32(data.len() as u32).await?;
        w.write_all(&data).await?;
        Ok(())
    }
    pub async fn recv<T: DeserializeOwned>(&mut self, r: &mut (impl AsyncRead + Unpin)) -> Result<T> {
        let len = r.read_u32().await? as usize;
        ensure!((16..=MAX).contains(&len), "无效消息长度");
        let mut data = vec![0; len];
        r.read_exact(&mut data).await?;
        let nonce = self.nonce()?;
        let body = self
            .key
            .open_in_place(nonce, aead::Aad::empty(), &mut data)
            .map_err(|_| anyhow!("邀请无效或已过期"))?;
        Ok(serde_json::from_slice(body)?)
    }
}

// Fresh challenges on both ends bind each direction to this connection.
pub(super) async fn handshake(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    secret: &Secret,
    local: &Hello,
) -> Result<(Hello, Cipher, Cipher)> {
    let mine = random()?;
    stream.write_all(&mine).await?;
    let mut theirs = [0; 32];
    stream.read_exact(&mut theirs).await?;
    ensure!(mine != theirs, "无效连接");
    let mut tx = Cipher::derive(secret, &mine, &theirs)?;
    let mut rx = Cipher::derive(secret, &theirs, &mine)?;
    tx.send(stream, local).await?;
    let mut peer: Hello = rx.recv(stream).await?;
    peer.ice_tcp &= local.ice_tcp;
    ensure!(
        peer.port >= 1024 && !peer.name.trim().is_empty() && peer.name.len() <= 160 && peer.room.len() <= 256,
        "无效房间信息"
    );
    Ok((peer, tx, rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invite_roundtrip() {
        let addr = "192.0.2.2:23456".parse().unwrap();
        let key = random().unwrap();
        assert_eq!(parse(&invite(addr, &key)).unwrap(), (addr, key));
        assert!(parse("loopcast://127.0.0.1:9000/🔑").is_err());
        assert!(parse(&invite(addr, &key)[..40]).is_err());
    }
    #[tokio::test]
    async fn wrong_invite_cannot_exchange_membership() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        let hello = Hello {
            ice_tcp: false,
            port: 54222,
            room: "test".into(),
            name: "guest".into(),
        };
        let (x, y) = tokio::join!(handshake(&mut a, &[1; 32], &hello), handshake(&mut b, &[2; 32], &hello));
        assert!(x.is_err() && y.is_err());
    }
}
