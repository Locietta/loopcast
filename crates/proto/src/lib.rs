//! Shared QUIC v4 wire protocol for `loopcast` clients and the headless
//! `loopcast-relay` SFU server.
//!
//! Transport layout:
//! - One reliable bidirectional stream per peer for length-prefixed JSON
//!   control messages (`ClientMsg` / `ServerMsg`).
//! - Unordered QUIC datagrams (RFC 9221) carrying:
//!   - [`AudioDatagram`] (`b'A'`): 48 kHz Opus voice and screen-share audio (highest priority).
//!   - [`video_dgram::VideoSymbolDatagram`] (`b'D'`): fixed-MTU video source & GF(2^8) RS parity symbols.
//!   - [`video_dgram::NackDatagram`] (`b'N'`): hop-by-hop selective deadline-aware NACK.
//!   - [`video_dgram::LinkFeedbackDatagram`] (`b'F'`): per-hop raw loss & Gilbert-Elliott burst telemetry.

pub mod bbr;
pub mod fec;
pub mod link;
pub mod reassembly;
pub mod scheduler;
pub mod video_dgram;

pub use link::{NetworkStats, SignalLevel};

use anyhow::{Context, Result, bail, ensure};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};

/// QUIC ALPN identifier for Loopcast Protocol v4 transport.
pub const ALPN: &[u8] = b"loopcast/4";

/// Wire protocol version carried in [`ClientMsg::Hello`].
pub const PROTOCOL_VERSION: u16 = 4;

/// Longest room name, in UTF-8 bytes, accepted by clients and the relay.
pub const MAX_ROOM_BYTES: usize = 256;

/// Longest display name, in UTF-8 bytes, accepted by clients and the relay.
pub const MAX_DISPLAY_NAME_BYTES: usize = 160;

/// Fixed-size BGRA pixels encoded as hex. Never forward an original image file.
pub const AVATAR_SIDE: u32 = 80;
pub fn valid_photo(data: &str) -> bool {
    data.is_empty()
        || (data.len() == (AVATAR_SIDE * AVATAR_SIDE * 8) as usize && data.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Maximum serialized control message length (64 KiB).
pub const MAX_CONTROL_FRAME: usize = 64 * 1024;

/// Maximum encoded video access unit payload (8 MiB).
pub const MAX_VIDEO_FRAME: usize = 8 * 1024 * 1024;

/// Maximum audio datagram payload (fits cleanly under EasyTier MTU 1360).
pub const MAX_AUDIO_DATAGRAM: usize = 1200;

/// QUIC application error code used when resetting a stale GOP stream.
pub const GOP_RESET_CODE: u32 = 0x01;

/// QUIC application error code used when a viewer unsubscribes mid-GOP.
pub const UNSUBSCRIBED_RESET_CODE: u32 = 0x02;

/// QUIC stream priority for the reliable room control channel (preempts video).
pub const PRIORITY_CONTROL: i32 = 100;

/// QUIC stream priority for the currently active video GOP stream.
pub const PRIORITY_VIDEO_ACTIVE: i32 = 10;

/// QUIC stream priority for a superseded video GOP stream finishing its tail.
pub const PRIORITY_VIDEO_DRAINING: i32 = 0;

/// Magic leading byte of a video GOP unidirectional stream.
pub const VIDEO_STREAM_MAGIC: u8 = b'V';

/// Magic leading byte of an audio QUIC datagram.
pub const AUDIO_DATAGRAM_MAGIC: u8 = b'A';

/// Fixed serialized size of [`GopHeader`] in bytes.
pub const GOP_HEADER_LEN: usize = 31;

/// Fixed serialized size of [`VideoFrameHeader`] in bytes.
pub const VIDEO_FRAME_HEADER_LEN: usize = 13;

/// Fixed serialized size of [`AudioDatagramHeader`] in bytes.
pub const AUDIO_DATAGRAM_HEADER_LEN: usize = 22;

/// Video frame flag indicating an IDR / keyframe with inline sequence headers.
pub const FRAME_FLAG_KEYFRAME: u8 = 1 << 0;

/// Video codecs negotiated across broadcaster hardware encode and viewer
/// hardware decode capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

impl VideoCodec {
    /// Highest compression efficiency first.
    pub const PREFERRED_ORDER: [Self; 3] = [Self::Av1, Self::Hevc, Self::H264];

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::H264),
            2 => Some(Self::Hevc),
            3 => Some(Self::Av1),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

/// Picks the highest-efficiency codec supported by the broadcaster's encoder
/// and every active viewer's decoder. If there are no viewers yet, returns the
/// broadcaster's best codec. Falls back to `None` only if no common codec exists.
pub fn negotiate_video_codec(encoder: &[VideoCodec], viewer_decoders: &[&[VideoCodec]]) -> Option<VideoCodec> {
    VideoCodec::PREFERRED_ORDER
        .into_iter()
        .find(|codec| encoder.contains(codec) && viewer_decoders.iter().all(|decoders| decoders.contains(codec)))
}

/// Audio stream kind carried in QUIC datagrams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum AudioKind {
    Voice = 0,
    ScreenAudio = 1,
}

impl AudioKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Voice),
            1 => Some(Self::ScreenAudio),
            _ => None,
        }
    }
}

/// Audio payload codec carried in QUIC datagrams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum AudioCodec {
    Opus = 1,
}

impl AudioCodec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Opus),
            _ => None,
        }
    }
}

/// Per-member state synchronized across the room.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSnapshot {
    pub peer_id: u32,
    pub display_name: String,
    #[serde(default)]
    pub avatar: u8,
    pub mic: bool,
    pub muted: bool,
    pub deafened: bool,
    pub sharing: bool,
    #[serde(default)]
    pub share_id: u64,
    pub stream_audio: bool,
    #[serde(default)]
    pub active_codec: Option<VideoCodec>,
    #[serde(default)]
    pub encode_codecs: Vec<VideoCodec>,
    #[serde(default)]
    pub decode_codecs: Vec<VideoCodec>,
    /// Relay-observed QUIC RTT to this peer in milliseconds (`None` on older relays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u32>,
    /// Relay-observed QUIC packet loss in parts-per-million (`None` on older relays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss_ppm: Option<u32>,
}

impl PeerSnapshot {
    pub fn network_stats(&self) -> Option<NetworkStats> {
        self.rtt_ms.map(|rtt_ms| NetworkStats {
            rtt_ms,
            loss_ppm: self.loss_ppm.unwrap_or(0),
        })
    }
}

/// Control messages sent from client to relay (or peer hub).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        protocol_version: u16,
        room: String,
        #[serde(default)]
        room_secret: String,
        display_name: String,
        #[serde(default)]
        encode_codecs: Vec<VideoCodec>,
        #[serde(default)]
        decode_codecs: Vec<VideoCodec>,
    },
    Profile {
        photo: String,
        display_name: String,
        avatar: u8,
    },
    Presence {
        #[serde(default)]
        share_id: u64,
        mic: bool,
        muted: bool,
        deafened: bool,
        sharing: bool,
        stream_audio: bool,
        #[serde(default)]
        active_codec: Option<VideoCodec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encode_codecs: Option<Vec<VideoCodec>>,
    },
    Chat {
        id: u64,
        text: String,
    },
    Watch {
        #[serde(default)]
        share_id: u64,
        streamer_id: u32,
        subscribe: bool,
    },
    RequestKeyframe {
        #[serde(default)]
        share_id: u64,
        streamer_id: u32,
    },
    ReceiverFeedback {
        #[serde(default)]
        share_id: u64,
        streamer_id: u32,
        estimated_bps: u32,
        loss_ppm: u32,
        rtt_ms: u32,
    },
}

/// Control messages sent from relay (or peer hub) to client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Welcome {
        #[serde(default)]
        protected: Option<bool>,
        #[serde(default)]
        profiles: bool,
        peer_id: u32,
        room: String,
        peers: Vec<PeerSnapshot>,
        relay_mode: bool,
    },
    Photo {
        peer_id: u32,
        photo: String,
    },
    PeerJoined(PeerSnapshot),
    PeerUpdated(PeerSnapshot),
    PeerLeft {
        peer_id: u32,
    },
    Chat {
        from_peer_id: u32,
        id: u64,
        text: String,
    },
    ChatAck {
        id: u64,
    },
    WatchersChanged {
        #[serde(default)]
        share_id: u64,
        count: u32,
        /// Only sent to the broadcaster. Older relays supply just the count.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        viewer_ids: Vec<u32>,
        #[serde(default)]
        negotiated_codec: Option<VideoCodec>,
    },
    RequestKeyframe {
        #[serde(default)]
        share_id: u64,
    },
    BitrateFeedback {
        #[serde(default)]
        share_id: u64,
        min_target_bps: u32,
        max_loss_ppm: u32,
        max_rtt_ms: u32,
    },
    WatchRejected {
        streamer_id: u32,
        #[serde(default)]
        share_id: u64,
        message: String,
    },
    Error {
        message: String,
    },
}

/// Encodes a control message into a length-prefixed (`u32 BE`) JSON frame.
pub fn encode_control<T: Serialize>(msg: &T) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(msg).context("serialize control message")?;
    ensure!(
        payload.len() <= MAX_CONTROL_FRAME,
        "control message exceeds {} bytes",
        MAX_CONTROL_FRAME
    );
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decodes a control message payload (without the 4-byte length prefix).
pub fn decode_control<T: for<'de> Deserialize<'de>>(payload: &[u8]) -> Result<T> {
    ensure!(
        payload.len() <= MAX_CONTROL_FRAME,
        "control message exceeds {} bytes",
        MAX_CONTROL_FRAME
    );
    serde_json::from_slice(payload).context("deserialize control message")
}

/// Color metadata for video streams. Zero means unspecified.
pub const COLOR_BT709: u8 = 1;
pub const COLOR_HDR: u8 = 2;

/// Fixed 31-byte header at the start of every video GOP unidirectional stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GopHeader {
    pub streamer_id: u32,
    pub gop_id: u64,
    pub share_id: u64,
    pub color_flags: u8,
    pub codec: VideoCodec,
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub flags: u16,
}

impl GopHeader {
    pub fn encode(&self) -> [u8; GOP_HEADER_LEN] {
        let mut out = [0u8; GOP_HEADER_LEN];
        out[0] = VIDEO_STREAM_MAGIC;
        out[1..5].copy_from_slice(&self.streamer_id.to_be_bytes());
        out[5..13].copy_from_slice(&self.gop_id.to_be_bytes());
        out[13..21].copy_from_slice(&self.share_id.to_be_bytes());
        out[21] = self.color_flags;
        out[22] = self.codec as u8;
        out[23..25].copy_from_slice(&self.width.to_be_bytes());
        out[25..27].copy_from_slice(&self.height.to_be_bytes());
        out[27..29].copy_from_slice(&self.fps.to_be_bytes());
        out[29..31].copy_from_slice(&self.flags.to_be_bytes());
        out
    }

    pub fn decode(mut bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() == GOP_HEADER_LEN, "invalid GOP header length");
        let magic = bytes.get_u8();
        ensure!(magic == VIDEO_STREAM_MAGIC, "invalid video stream magic {magic:#x}");
        let streamer_id = bytes.get_u32();
        let gop_id = bytes.get_u64();
        let share_id = bytes.get_u64();
        let color_flags = bytes.get_u8();
        let codec_raw = bytes.get_u8();
        let codec = VideoCodec::from_u8(codec_raw).with_context(|| format!("unknown video codec {codec_raw}"))?;
        let width = bytes.get_u16();
        let height = bytes.get_u16();
        let fps = bytes.get_u16();
        let flags = bytes.get_u16();
        Ok(Self {
            streamer_id,
            gop_id,
            share_id,
            color_flags,
            codec,
            width,
            height,
            fps,
            flags,
        })
    }
}

/// Fixed 13-byte header preceding each encoded access unit inside a GOP stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameHeader {
    pub timestamp_us: i64,
    pub flags: u8,
    pub payload_len: u32,
}

impl VideoFrameHeader {
    pub fn is_keyframe(self) -> bool {
        (self.flags & FRAME_FLAG_KEYFRAME) != 0
    }

    pub fn encode(&self) -> [u8; VIDEO_FRAME_HEADER_LEN] {
        let mut out = [0u8; VIDEO_FRAME_HEADER_LEN];
        out[0..8].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[8] = self.flags;
        out[9..13].copy_from_slice(&self.payload_len.to_be_bytes());
        out
    }

    pub fn decode(mut bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() == VIDEO_FRAME_HEADER_LEN, "invalid frame header length");
        let timestamp_us = bytes.get_i64();
        let flags = bytes.get_u8();
        let payload_len = bytes.get_u32();
        ensure!(
            payload_len as usize <= MAX_VIDEO_FRAME,
            "video frame payload {} exceeds limit {}",
            payload_len,
            MAX_VIDEO_FRAME
        );
        Ok(Self {
            timestamp_us,
            flags,
            payload_len,
        })
    }
}

/// Fixed 22-byte header of an unordered audio QUIC datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioDatagramHeader {
    pub kind: AudioKind,
    pub codec: AudioCodec,
    pub channels: u8,
    pub sender_id: u32,
    pub share_id: u64,
    pub seq: u16,
    pub timestamp_ms: u32,
}

/// Full decoded audio datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDatagram {
    pub header: AudioDatagramHeader,
    pub payload: Bytes,
}

impl AudioDatagram {
    pub fn encode(&self) -> Result<Bytes> {
        ensure!(
            (self.header.kind == AudioKind::Voice) == (self.header.share_id == 0),
            "invalid audio share ID"
        );
        let total = AUDIO_DATAGRAM_HEADER_LEN + self.payload.len();
        ensure!(
            total <= MAX_AUDIO_DATAGRAM,
            "audio datagram {total} bytes exceeds {MAX_AUDIO_DATAGRAM}"
        );
        let mut buf = BytesMut::with_capacity(total);
        buf.put_u8(AUDIO_DATAGRAM_MAGIC);
        buf.put_u8(self.header.kind as u8);
        buf.put_u8(self.header.codec as u8);
        buf.put_u8(self.header.channels);
        buf.put_u32(self.header.sender_id);
        buf.put_u64(self.header.share_id);
        buf.put_u16(self.header.seq);
        buf.put_u32(self.header.timestamp_ms);
        buf.extend_from_slice(&self.payload);
        Ok(buf.freeze())
    }

    /// Parses and validates the fixed 22-byte header without cloning the backing buffer.
    pub fn parse_header(raw: &[u8]) -> Result<AudioDatagramHeader> {
        if raw.len() < AUDIO_DATAGRAM_HEADER_LEN || raw.len() > MAX_AUDIO_DATAGRAM {
            bail!("invalid audio datagram length {}", raw.len());
        }
        let mut hdr = &raw[..AUDIO_DATAGRAM_HEADER_LEN];
        let magic = hdr.get_u8();
        ensure!(magic == AUDIO_DATAGRAM_MAGIC, "invalid audio datagram magic {magic:#x}");
        let kind_raw = hdr.get_u8();
        let kind = AudioKind::from_u8(kind_raw).with_context(|| format!("unknown audio kind {kind_raw}"))?;
        let codec_raw = hdr.get_u8();
        let codec = AudioCodec::from_u8(codec_raw).with_context(|| format!("unknown audio codec {codec_raw}"))?;
        let channels = hdr.get_u8();
        ensure!(matches!(channels, 1 | 2), "unsupported channel count {channels}");
        let sender_id = hdr.get_u32();
        let share_id = hdr.get_u64();
        ensure!((kind == AudioKind::Voice) == (share_id == 0), "invalid audio share ID");
        let seq = hdr.get_u16();
        let timestamp_ms = hdr.get_u32();
        Ok(AudioDatagramHeader {
            kind,
            codec,
            channels,
            sender_id,
            share_id,
            seq,
            timestamp_ms,
        })
    }

    pub fn decode(bytes: Bytes) -> Result<Self> {
        let header = Self::parse_header(&bytes)?;
        Ok(Self {
            header,
            payload: bytes.slice(AUDIO_DATAGRAM_HEADER_LEN..),
        })
    }

    /// Rewrites `sender_id` in a newly allocated buffer for borrowed slices.
    pub fn stamp_sender(raw: &[u8], sender_id: u32) -> Result<Bytes> {
        ensure!(
            raw.len() >= AUDIO_DATAGRAM_HEADER_LEN && raw.len() <= MAX_AUDIO_DATAGRAM,
            "invalid audio datagram length {}",
            raw.len()
        );
        ensure!(raw[0] == AUDIO_DATAGRAM_MAGIC, "invalid audio datagram magic");
        let mut out = BytesMut::from(raw);
        out[4..8].copy_from_slice(&sender_id.to_be_bytes());
        Ok(out.freeze())
    }

    /// Rewrites `sender_id` in-place when `raw` is uniquely owned, avoiding an allocation.
    pub fn stamp_sender_bytes(raw: Bytes, sender_id: u32) -> Result<Bytes> {
        ensure!(
            raw.len() >= AUDIO_DATAGRAM_HEADER_LEN && raw.len() <= MAX_AUDIO_DATAGRAM,
            "invalid audio datagram length {}",
            raw.len()
        );
        ensure!(raw[0] == AUDIO_DATAGRAM_MAGIC, "invalid audio datagram magic");
        let mut out = match raw.try_into_mut() {
            Ok(buf) => buf,
            Err(shared) => BytesMut::from(&shared[..]),
        };
        out[4..8].copy_from_slice(&sender_id.to_be_bytes());
        Ok(out.freeze())
    }
}

/// Parses the next length-prefixed video frame from `buf`, returning its
/// decoded header and complete wire bytes (`VideoFrameHeader` + payload) as a
/// zero-copy `Bytes` slice when fully buffered.
pub fn split_next_frame_packet(buf: &mut BytesMut) -> Result<Option<(VideoFrameHeader, Bytes)>> {
    if buf.len() < VIDEO_FRAME_HEADER_LEN {
        return Ok(None);
    }
    let header = VideoFrameHeader::decode(&buf[..VIDEO_FRAME_HEADER_LEN])?;
    let total = VIDEO_FRAME_HEADER_LEN + header.payload_len as usize;
    if buf.len() < total {
        return Ok(None);
    }
    Ok(Some((header, buf.split_to(total).freeze())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_highest_common_codec() {
        let all = [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264];
        let hevc_h264 = [VideoCodec::Hevc, VideoCodec::H264];
        let h264_only = [VideoCodec::H264];

        assert_eq!(negotiate_video_codec(&all, &[]), Some(VideoCodec::Av1));
        assert_eq!(negotiate_video_codec(&all, &[&all, &all]), Some(VideoCodec::Av1));
        assert_eq!(negotiate_video_codec(&all, &[&all, &hevc_h264]), Some(VideoCodec::Hevc));
        assert_eq!(
            negotiate_video_codec(&all, &[&all, &hevc_h264, &h264_only]),
            Some(VideoCodec::H264)
        );
        assert_eq!(negotiate_video_codec(&[VideoCodec::Av1], &[&h264_only]), None);
    }

    #[test]
    fn v4_rejects_old_audio_codecs_and_defaults_missing_share_id() {
        assert_eq!(PROTOCOL_VERSION, 4);
        assert_eq!(ALPN, b"loopcast/4");
        assert_eq!(AudioCodec::from_u8(2), None);
        assert_eq!(AudioCodec::from_u8(3), None);
        let msg: ServerMsg = decode_control(br#"{"type":"request_keyframe"}"#).unwrap();
        assert_eq!(msg, ServerMsg::RequestKeyframe { share_id: 0 });
    }

    #[test]
    fn legacy_peer_snapshot_without_network_fields() {
        let legacy = r#"{"peer_id":1,"display_name":"小林","mic":true,"muted":false,"deafened":false,"sharing":false,"stream_audio":false}"#;
        let decoded: PeerSnapshot = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.network_stats(), None);
        assert_eq!(decoded.avatar, 0);
    }

    #[test]
    fn old_relays_can_omit_viewer_ids() {
        let msg: ServerMsg = serde_json::from_str(r#"{"type":"watchers_changed","share_id":7,"count":2}"#).unwrap();
        assert!(matches!(msg, ServerMsg::WatchersChanged {count: 2, viewer_ids, ..} if viewer_ids.is_empty()));
    }

    #[test]
    fn control_roundtrip_and_length_prefix() {
        let msg = ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            room: "weekend".into(),
            room_secret: "secret-1".into(),
            display_name: "小林".into(),
            encode_codecs: vec![VideoCodec::Av1, VideoCodec::H264],
            decode_codecs: vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        };
        let framed = encode_control(&msg).unwrap();
        let len = u32::from_be_bytes(framed[..4].try_into().unwrap()) as usize;
        assert_eq!(len, framed.len() - 4);
        let decoded: ClientMsg = decode_control(&framed[4..]).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn gop_and_frame_headers_roundtrip() {
        let gop = GopHeader {
            streamer_id: 42,
            share_id: u64::MAX,
            color_flags: COLOR_BT709,
            gop_id: 987_654_321,
            codec: VideoCodec::Av1,
            width: 2560,
            height: 1440,
            fps: 60,
            flags: 0,
        };
        assert_eq!(GopHeader::decode(&gop.encode()).unwrap(), gop);

        let frame = VideoFrameHeader {
            timestamp_us: 1_700_000_123_456,
            flags: FRAME_FLAG_KEYFRAME,
            payload_len: 128_000,
        };
        let decoded = VideoFrameHeader::decode(&frame.encode()).unwrap();
        assert_eq!(decoded, frame);
        assert!(decoded.is_keyframe());
    }

    #[test]
    fn audio_datagram_roundtrip_and_sender_stamp() {
        let pkt = AudioDatagram {
            header: AudioDatagramHeader {
                kind: AudioKind::ScreenAudio,
                codec: AudioCodec::Opus,
                channels: 2,
                sender_id: 0,
                share_id: 42,
                seq: 77,
                timestamp_ms: 12_345,
            },
            payload: Bytes::from_static(&[1, 2, 3, 4, 5]),
        };
        let raw = pkt.encode().unwrap();
        let stamped = AudioDatagram::stamp_sender(&raw, 99).unwrap();
        let mut expected = pkt.clone();
        expected.header.sender_id = 99;
        assert_eq!(AudioDatagram::decode(stamped).unwrap(), expected);

        // Uniquely owned Bytes is stamped in-place without reallocating.
        let owned = pkt.encode().unwrap();
        let ptr_before = owned.as_ptr();
        let hdr = AudioDatagram::parse_header(&owned).unwrap();
        assert_eq!(hdr.kind, AudioKind::ScreenAudio);
        let in_place = AudioDatagram::stamp_sender_bytes(owned, 123).unwrap();
        assert_eq!(in_place.as_ptr(), ptr_before);
        assert_eq!(AudioDatagram::decode(in_place).unwrap().header.sender_id, 123);

        // Shared Bytes gracefully falls back to cloning.
        let shared = pkt.encode().unwrap();
        let keep_ref = shared.clone();
        let stamped_shared = AudioDatagram::stamp_sender_bytes(shared, 456).unwrap();
        assert_ne!(stamped_shared.as_ptr(), keep_ref.as_ptr());
        assert_eq!(AudioDatagram::decode(stamped_shared).unwrap().header.sender_id, 456);
    }

    #[test]
    fn split_next_frame_packet_handles_partial_coalesced_and_oversized_frames() {
        let f1 = VideoFrameHeader {
            timestamp_us: 100,
            flags: FRAME_FLAG_KEYFRAME,
            payload_len: 4,
        };
        let f2 = VideoFrameHeader {
            timestamp_us: 200,
            flags: 0,
            payload_len: 3,
        };
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&f1.encode()[..5]);
        assert!(split_next_frame_packet(&mut buf).unwrap().is_none());
        buf.extend_from_slice(&f1.encode()[5..]);
        buf.extend_from_slice(b"ab");
        assert!(split_next_frame_packet(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b"cd");
        buf.extend_from_slice(&f2.encode());
        buf.extend_from_slice(b"xyz");

        let (h1, p1) = split_next_frame_packet(&mut buf).unwrap().unwrap();
        assert_eq!(h1, f1);
        assert_eq!(&p1[VIDEO_FRAME_HEADER_LEN..], b"abcd");
        let (h2, p2) = split_next_frame_packet(&mut buf).unwrap().unwrap();
        assert_eq!(h2, f2);
        assert_eq!(&p2[VIDEO_FRAME_HEADER_LEN..], b"xyz");
        assert!(buf.is_empty());

        // Oversized payload_len is rejected before reading the body.
        let bad = VideoFrameHeader {
            timestamp_us: 0,
            flags: 0,
            payload_len: (MAX_VIDEO_FRAME + 1) as u32,
        };
        buf.extend_from_slice(&bad.encode());
        assert!(split_next_frame_packet(&mut buf).is_err());
    }
}
