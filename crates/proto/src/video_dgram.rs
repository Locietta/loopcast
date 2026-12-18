//! Protocol v4 QUIC DATAGRAM video framing, selective NACK, fast per-hop
//! loss/burst feedback, and intra-frame interleaved block packetization.
//!
//! Wire size budget (fits under QUIC's mandatory 1200-byte minimum MTU even
//! before PMTUD completes, with zero re-fragmentation on MTU shrink):
//! - QUIC minimum payload at 1200 MTU: `1162` bytes (38 B QUIC framing/AEAD)
//! - `VIDEO_SYMBOL_HEADER_LEN`: `48` bytes
//! - `VIDEO_SYMBOL_BYTES`: `1112` bytes
//! - Max video symbol datagram: `48 + 1112 = 1160 <= 1162` bytes.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::fec::{MAX_PARITY_SYMBOLS, MAX_SOURCE_SYMBOLS, encode_parity_symbol};
use crate::{MAX_VIDEO_FRAME, VideoCodec};

/// Leading magic byte of a Protocol v4 video symbol datagram (source or RS parity).
pub const VIDEO_DATAGRAM_MAGIC: u8 = b'D';

/// Leading magic byte of a Protocol v4 selective NACK datagram.
pub const NACK_DATAGRAM_MAGIC: u8 = b'N';

/// Leading magic byte of a Protocol v4 per-hop link loss/burst feedback datagram.
pub const LINK_FB_DATAGRAM_MAGIC: u8 = b'F';

/// Fixed serialized header size of [`VideoSymbolHeader`] in bytes.
pub const VIDEO_SYMBOL_HEADER_LEN: usize = 48;

/// Fixed source/parity symbol payload size in bytes (`48 + 1112 = 1160 <= 1162`).
pub const VIDEO_SYMBOL_BYTES: usize = 1112;

/// Maximum serialized size of a video symbol datagram.
pub const MAX_VIDEO_DATAGRAM: usize = VIDEO_SYMBOL_HEADER_LEN + VIDEO_SYMBOL_BYTES;

/// Fixed serialized size of [`NackDatagram`] in bytes.
pub const NACK_DATAGRAM_LEN: usize = 26;

/// Fixed serialized size of [`LinkFeedbackDatagram`] in bytes.
pub const LINK_FB_DATAGRAM_LEN: usize = 28;

/// Bit flags inside [`VideoSymbolHeader::flags`].
pub const VIDEO_FLAG_KEYFRAME: u8 = 1 << 0;
pub const VIDEO_FLAG_PARITY: u8 = 1 << 1;
pub const VIDEO_FLAG_REPAIR: u8 = 1 << 2;
pub const VIDEO_FLAG_DISCARDABLE: u8 = 1 << 3;
const COLOR_SHIFT: u8 = 4;
const COLOR_MASK: u8 = 0b11 << COLOR_SHIFT;
const CODEC_SHIFT: u8 = 6;
const CODEC_MASK: u8 = 0b11 << CODEC_SHIFT;

/// Maximum FEC blocks per frame (`u8::MAX = 255` -> up to `255 * 32 * 1100 = 8.97 MiB`).
pub const MAX_BLOCKS_PER_FRAME: usize = 255;

/// Self-describing 48-byte header of a Protocol v4 video symbol datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoSymbolHeader {
    pub streamer_id: u32,
    pub share_id: u64,
    pub gop_id: u32,
    pub frame_id: u32,
    pub timestamp_us: i64,
    pub frame_len: u32,
    pub block_id: u8,
    pub total_blocks: u8,
    pub symbol_id: u8,
    pub k: u8,
    pub m: u8,
    pub fps: u8,
    pub width: u16,
    pub height: u16,
    pub tx_seq: u32,
    pub codec: VideoCodec,
    pub color_flags: u8,
    pub keyframe: bool,
    pub parity: bool,
    pub repair: bool,
    pub discardable: bool,
}

impl VideoSymbolHeader {
    #[inline]
    pub fn pack_flags(&self) -> u8 {
        let mut f = 0u8;
        if self.keyframe {
            f |= VIDEO_FLAG_KEYFRAME;
        }
        if self.parity {
            f |= VIDEO_FLAG_PARITY;
        }
        if self.repair {
            f |= VIDEO_FLAG_REPAIR;
        }
        if self.discardable {
            f |= VIDEO_FLAG_DISCARDABLE;
        }
        f |= (self.color_flags & 0b11) << COLOR_SHIFT;
        f |= ((self.codec as u8) & 0b11) << CODEC_SHIFT;
        f
    }

    #[inline]
    pub fn encode(&self) -> [u8; VIDEO_SYMBOL_HEADER_LEN] {
        let mut out = [0u8; VIDEO_SYMBOL_HEADER_LEN];
        out[0] = VIDEO_DATAGRAM_MAGIC;
        out[1] = self.pack_flags();
        out[2..6].copy_from_slice(&self.streamer_id.to_be_bytes());
        out[6..14].copy_from_slice(&self.share_id.to_be_bytes());
        out[14..18].copy_from_slice(&self.gop_id.to_be_bytes());
        out[18..22].copy_from_slice(&self.frame_id.to_be_bytes());
        out[22..30].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[30..34].copy_from_slice(&self.frame_len.to_be_bytes());
        out[34] = self.block_id;
        out[35] = self.total_blocks;
        out[36] = self.symbol_id;
        out[37] = self.k;
        out[38] = self.m;
        out[39] = self.fps;
        out[40..42].copy_from_slice(&self.width.to_be_bytes());
        out[42..44].copy_from_slice(&self.height.to_be_bytes());
        out[44..48].copy_from_slice(&self.tx_seq.to_be_bytes());
        out
    }

    #[inline]
    pub fn decode(raw: &[u8]) -> Result<Self> {
        ensure!(
            raw.len() >= VIDEO_SYMBOL_HEADER_LEN,
            "video symbol datagram too short ({})",
            raw.len()
        );
        let mut b = &raw[..VIDEO_SYMBOL_HEADER_LEN];
        let magic = b.get_u8();
        ensure!(magic == VIDEO_DATAGRAM_MAGIC, "invalid video datagram magic {magic:#x}");
        let flags = b.get_u8();
        let codec_raw = (flags & CODEC_MASK) >> CODEC_SHIFT;
        let codec = VideoCodec::from_u8(codec_raw).with_context(|| format!("unknown video codec {codec_raw}"))?;
        let color_flags = (flags & COLOR_MASK) >> COLOR_SHIFT;
        let streamer_id = b.get_u32();
        let share_id = b.get_u64();
        let gop_id = b.get_u32();
        let frame_id = b.get_u32();
        let timestamp_us = b.get_i64();
        let frame_len = b.get_u32();
        let block_id = b.get_u8();
        let total_blocks = b.get_u8();
        let symbol_id = b.get_u8();
        let k = b.get_u8();
        let m = b.get_u8();
        let fps = b.get_u8();
        let width = b.get_u16();
        let height = b.get_u16();
        let tx_seq = b.get_u32();

        ensure!(share_id != 0, "video datagram share_id must be nonzero");
        ensure!(
            frame_len > 0 && frame_len as usize <= MAX_VIDEO_FRAME,
            "invalid video frame_len {frame_len}"
        );
        ensure!(
            total_blocks >= 1 && block_id < total_blocks,
            "invalid block_id {block_id}/{total_blocks}"
        );
        ensure!(k >= 1 && (k as usize) <= MAX_SOURCE_SYMBOLS, "invalid RS k={k}");
        ensure!((m as usize) <= MAX_PARITY_SYMBOLS, "invalid RS m={m}");
        let parity = (flags & VIDEO_FLAG_PARITY) != 0;
        if parity {
            ensure!(
                symbol_id >= k && (symbol_id as usize) < (k as usize) + MAX_PARITY_SYMBOLS,
                "invalid parity symbol_id {symbol_id} for k={k}"
            );
        } else {
            ensure!(symbol_id < k, "invalid source symbol_id {symbol_id} for k={k}");
        }

        Ok(Self {
            streamer_id,
            share_id,
            gop_id,
            frame_id,
            timestamp_us,
            frame_len,
            block_id,
            total_blocks,
            symbol_id,
            k,
            m,
            fps,
            width,
            height,
            tx_seq,
            codec,
            color_flags,
            keyframe: (flags & VIDEO_FLAG_KEYFRAME) != 0,
            parity,
            repair: (flags & VIDEO_FLAG_REPAIR) != 0,
            discardable: (flags & VIDEO_FLAG_DISCARDABLE) != 0,
        })
    }
}

/// Complete decoded video symbol datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSymbolDatagram {
    pub header: VideoSymbolHeader,
    pub payload: Bytes,
}

impl VideoSymbolDatagram {
    pub fn encode(&self) -> Result<Bytes> {
        ensure!(
            !self.payload.is_empty() && self.payload.len() <= VIDEO_SYMBOL_BYTES,
            "invalid video symbol payload length {}",
            self.payload.len()
        );
        let mut buf = BytesMut::with_capacity(VIDEO_SYMBOL_HEADER_LEN + self.payload.len());
        buf.extend_from_slice(&self.header.encode());
        buf.extend_from_slice(&self.payload);
        Ok(buf.freeze())
    }

    pub fn decode(raw: Bytes) -> Result<Self> {
        if raw.len() <= VIDEO_SYMBOL_HEADER_LEN || raw.len() > MAX_VIDEO_DATAGRAM {
            bail!("invalid video symbol datagram length {}", raw.len());
        }
        let header = VideoSymbolHeader::decode(&raw)?;
        Ok(Self {
            header,
            payload: raw.slice(VIDEO_SYMBOL_HEADER_LEN..),
        })
    }

    /// Rewrites only `tx_seq` in-place when uniquely owned (called at actual wire
    /// transmission time so scheduler expiry/reordering never creates phantom gaps).
    pub fn stamp_tx_seq(raw: Bytes, tx_seq: u32) -> Bytes {
        if raw.len() < VIDEO_SYMBOL_HEADER_LEN || raw[0] != VIDEO_DATAGRAM_MAGIC {
            return raw;
        }
        let mut out = match raw.try_into_mut() {
            Ok(buf) => buf,
            Err(shared) => BytesMut::from(&shared[..]),
        };
        out[44..48].copy_from_slice(&tx_seq.to_be_bytes());
        out.freeze()
    }

    /// Rewrites `streamer_id`, `m`, `repair` flag, and `tx_seq` on an encoded
    /// symbol datagram in-place when uniquely owned, or clones into a new buffer.
    /// Zero-copy no-op when all four fields already match.
    pub fn restamp(raw: Bytes, streamer_id: u32, m: u8, repair: bool, tx_seq: u32) -> Result<Bytes> {
        ensure!(
            raw.len() > VIDEO_SYMBOL_HEADER_LEN && raw.len() <= MAX_VIDEO_DATAGRAM,
            "invalid video symbol datagram length {}",
            raw.len()
        );
        ensure!(raw[0] == VIDEO_DATAGRAM_MAGIC, "invalid video datagram magic");
        let id_bytes = streamer_id.to_be_bytes();
        let seq_bytes = tx_seq.to_be_bytes();
        let has_repair = (raw[1] & VIDEO_FLAG_REPAIR) != 0;
        if has_repair == repair && raw[2..6] == id_bytes && raw[38] == m && raw[44..48] == seq_bytes {
            return Ok(raw);
        }
        let mut out = match raw.try_into_mut() {
            Ok(buf) => buf,
            Err(shared) => BytesMut::from(&shared[..]),
        };
        if repair {
            out[1] |= VIDEO_FLAG_REPAIR;
        } else {
            out[1] &= !VIDEO_FLAG_REPAIR;
        }
        out[2..6].copy_from_slice(&id_bytes);
        out[38] = m;
        out[44..48].copy_from_slice(&seq_bytes);
        Ok(out.freeze())
    }
}

/// Fast selective NACK datagram (`26` bytes) requesting missing source symbols
/// of a specific `(frame_id, block_id)` before its playout deadline expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NackDatagram {
    pub keyframe: bool,
    pub streamer_id: u32,
    pub share_id: u64,
    pub frame_id: u32,
    pub block_id: u8,
    pub k: u8,
    /// Bit `i` = 1 indicates source symbol `i` (`0..k`) is missing.
    pub missing_bitmap: u32,
    pub remaining_deadline_ms: u16,
}

impl NackDatagram {
    pub fn encode(&self) -> Bytes {
        let mut out = BytesMut::with_capacity(NACK_DATAGRAM_LEN);
        out.put_u8(NACK_DATAGRAM_MAGIC);
        out.put_u8(u8::from(self.keyframe));
        out.put_u32(self.streamer_id);
        out.put_u64(self.share_id);
        out.put_u32(self.frame_id);
        out.put_u8(self.block_id);
        out.put_u8(self.k);
        out.put_u32(self.missing_bitmap);
        out.put_u16(self.remaining_deadline_ms);
        out.freeze()
    }

    #[inline]
    pub fn decode(raw: &[u8]) -> Result<Self> {
        ensure!(
            raw.len() == NACK_DATAGRAM_LEN,
            "invalid NACK datagram length {}",
            raw.len()
        );
        let mut b = raw;
        let magic = b.get_u8();
        ensure!(magic == NACK_DATAGRAM_MAGIC, "invalid NACK magic {magic:#x}");
        let flags = b.get_u8();
        let streamer_id = b.get_u32();
        let share_id = b.get_u64();
        let frame_id = b.get_u32();
        let block_id = b.get_u8();
        let k = b.get_u8();
        let missing_bitmap = b.get_u32();
        let remaining_deadline_ms = b.get_u16();
        ensure!(
            share_id != 0 && k >= 1 && (k as usize) <= MAX_SOURCE_SYMBOLS,
            "invalid NACK metadata"
        );
        Ok(Self {
            keyframe: (flags & 1) != 0,
            streamer_id,
            share_id,
            frame_id,
            block_id,
            k,
            missing_bitmap,
            remaining_deadline_ms,
        })
    }
}

/// Fast per-hop link loss & Gilbert-Elliott burst telemetry datagram (`28` bytes),
/// emitted every ~100 ms from receiver to sender on each QUIC hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkFeedbackDatagram {
    /// `0` when sent relay -> streamer (uplink feedback); `streamer_id` when sent viewer -> relay.
    pub streamer_id: u32,
    pub share_id: u64,
    /// Smoothed raw video datagram loss rate on this hop in parts-per-million (`0..=1_000_000`).
    pub raw_loss_ppm: u32,
    /// Measured average consecutive missing `tx_seq` run length × 100 (`100` = 1.00 = independent).
    pub avg_burst_x100: u16,
    /// Cumulative blocks recovered via RS FEC on this hop.
    pub fec_recovered: u32,
    /// Cumulative blocks expired unrecovered on this hop.
    pub fec_unrecovered: u32,
}

impl LinkFeedbackDatagram {
    pub fn encode(&self) -> Bytes {
        let mut out = BytesMut::with_capacity(LINK_FB_DATAGRAM_LEN);
        out.put_u8(LINK_FB_DATAGRAM_MAGIC);
        out.put_u8(0);
        out.put_u32(self.streamer_id);
        out.put_u64(self.share_id);
        out.put_u32(self.raw_loss_ppm);
        out.put_u16(self.avg_burst_x100);
        out.put_u32(self.fec_recovered);
        out.put_u32(self.fec_unrecovered);
        out.freeze()
    }

    #[inline]
    pub fn decode(raw: &[u8]) -> Result<Self> {
        ensure!(
            raw.len() == LINK_FB_DATAGRAM_LEN,
            "invalid link feedback datagram length {}",
            raw.len()
        );
        let mut b = raw;
        let magic = b.get_u8();
        ensure!(
            magic == LINK_FB_DATAGRAM_MAGIC,
            "invalid link feedback magic {magic:#x}"
        );
        let _reserved = b.get_u8();
        let streamer_id = b.get_u32();
        let share_id = b.get_u64();
        let raw_loss_ppm = b.get_u32().min(1_000_000);
        let avg_burst_x100 = b.get_u16().clamp(100, 3200);
        let fec_recovered = b.get_u32();
        let fec_unrecovered = b.get_u32();
        Ok(Self {
            streamer_id,
            share_id,
            raw_loss_ppm,
            avg_burst_x100,
            fec_recovered,
            fec_unrecovered,
        })
    }
}

/// Computes `(total_blocks, base_k)` for splitting a frame of `frame_len` bytes
/// into balanced FEC blocks with `k <= MAX_SOURCE_SYMBOLS`.
pub fn plan_frame_blocks(frame_len: usize) -> Result<(usize, usize)> {
    plan_frame_blocks_for_burst(frame_len, 1.0)
}

/// Computes `(total_blocks, base_k)` with burst-aware intra-frame interleaving:
/// under Gilbert-Elliott burst loss (`avg_burst >= 1.5`), splits medium frames
/// across 2–4 interleaved blocks so consecutive packet drops spread across
/// independent RS blocks instead of overwhelming a single block.
pub fn plan_frame_blocks_for_burst(frame_len: usize, avg_burst: f64) -> Result<(usize, usize)> {
    ensure!(
        frame_len > 0 && frame_len <= MAX_VIDEO_FRAME,
        "invalid video frame_len {frame_len}"
    );
    let total_symbols = frame_len.div_ceil(VIDEO_SYMBOL_BYTES);
    let base_blocks = total_symbols.div_ceil(MAX_SOURCE_SYMBOLS);
    let min_blocks = if avg_burst >= 1.5 {
        if total_symbols >= 40 {
            4
        } else if total_symbols >= 30 {
            3
        } else if total_symbols >= 20 {
            2
        } else {
            1
        }
    } else {
        1
    };
    let total_blocks = base_blocks.max(min_blocks).min(total_symbols);
    ensure!(
        total_blocks <= MAX_BLOCKS_PER_FRAME,
        "frame requires {total_blocks} blocks (max {MAX_BLOCKS_PER_FRAME})"
    );
    let balanced_k = total_symbols.div_ceil(total_blocks);
    Ok((total_blocks, balanced_k))
}

/// Deterministic source symbol count `k` for block `block_id` of a frame with
/// `frame_len` bytes split across `total_blocks` blocks. Identical on sender,
/// relay, and receiver (`sum_{b=0..total_blocks} block_k == total_symbols`).
#[inline]
pub fn block_k(frame_len: usize, block_id: usize, total_blocks: usize) -> usize {
    let total_symbols = frame_len.div_ceil(VIDEO_SYMBOL_BYTES);
    let base = total_symbols / total_blocks.max(1);
    let rem = total_symbols % total_blocks.max(1);
    (if block_id < rem { base + 1 } else { base }).clamp(1, MAX_SOURCE_SYMBOLS)
}

/// Returns the fixed symbol byte size used within block `block_id` of a frame
/// with `frame_len` bytes. All source & parity symbols in a block share the
/// exact same padded length (`<= VIDEO_SYMBOL_BYTES`) so small 1-block frames
/// do not waste wire bytes on padding!
#[inline]
pub fn block_symbol_len(frame_len: usize, block_id: usize, total_blocks: usize) -> usize {
    if total_blocks == 1 && block_id == 0 && frame_len < VIDEO_SYMBOL_BYTES {
        frame_len.max(1)
    } else {
        VIDEO_SYMBOL_BYTES
    }
}

/// Metadata required to packetize one encoded video frame into Protocol v4 blocks.
#[derive(Clone, Copy, Debug)]
pub struct FramePacketizeMeta {
    pub streamer_id: u32,
    pub share_id: u64,
    pub gop_id: u32,
    pub frame_id: u32,
    pub timestamp_us: i64,
    pub codec: VideoCodec,
    pub color_flags: u8,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub keyframe: bool,
}

/// One packetized FEC block (all `k` source payloads + optional `m` RS parity payloads).
#[derive(Clone, Debug)]
pub struct PacketizedBlock {
    pub block_id: u8,
    pub total_blocks: u8,
    pub k: u8,
    pub m: u8,
    pub sym_len: usize,
    pub sources: Vec<Bytes>,
    pub parities: Vec<Bytes>,
}

/// Splits an encoded video frame into balanced FEC blocks (`k <= 32`) and
/// optionally generates `m` systematic RS parity symbols per block via `choose_m`.
pub fn packetize_frame(
    meta: FramePacketizeMeta,
    frame_data: &[u8],
    choose_m: impl FnMut(usize, usize, usize) -> usize,
) -> Result<Vec<PacketizedBlock>> {
    packetize_frame_for_burst(meta, frame_data, 1.0, choose_m)
}

/// Burst-aware variant of [`packetize_frame`] that splits medium frames into
/// 2–4 interleaved blocks when `avg_burst >= 1.5`, encoding source and RS parity
/// symbols directly into wire `BytesMut` buffers with zero intermediate copies.
pub fn packetize_frame_for_burst(
    meta: FramePacketizeMeta,
    frame_data: &[u8],
    avg_burst: f64,
    mut choose_m: impl FnMut(usize, usize, usize) -> usize,
) -> Result<Vec<PacketizedBlock>> {
    let frame_len = frame_data.len();
    let (total_blocks, _base_k) = plan_frame_blocks_for_burst(frame_len, avg_burst)?;
    let interleave_depth = total_blocks.min(4);
    let mut blocks = Vec::with_capacity(total_blocks);

    let mut offset = 0usize;

    for block_idx in 0..total_blocks {
        let k = block_k(frame_len, block_idx, total_blocks);
        let sym_len = block_symbol_len(frame_len, block_idx, total_blocks);
        let m = choose_m(k, total_blocks, interleave_depth).min(MAX_PARITY_SYMBOLS);
        let wire_len = VIDEO_SYMBOL_HEADER_LEN + sym_len;

        let mut hdr = VideoSymbolHeader {
            streamer_id: meta.streamer_id,
            share_id: meta.share_id,
            gop_id: meta.gop_id,
            frame_id: meta.frame_id,
            timestamp_us: meta.timestamp_us,
            frame_len: frame_len as u32,
            block_id: block_idx as u8,
            total_blocks: total_blocks as u8,
            symbol_id: 0,
            k: k as u8,
            m: m as u8,
            fps: meta.fps,
            width: meta.width,
            height: meta.height,
            tx_seq: 0,
            codec: meta.codec,
            color_flags: meta.color_flags,
            keyframe: meta.keyframe,
            parity: false,
            repair: false,
            discardable: false,
        };
        let mut hdr_bytes = hdr.encode();

        let mut sources = Vec::with_capacity(k);
        for sym_idx in 0..k {
            hdr_bytes[36] = sym_idx as u8;
            let take = (frame_len - offset).min(sym_len);
            let mut wire = BytesMut::with_capacity(wire_len);
            wire.extend_from_slice(&hdr_bytes);
            if take > 0 {
                wire.extend_from_slice(&frame_data[offset..offset + take]);
                offset += take;
            }
            if take < sym_len {
                wire.put_bytes(0, sym_len - take);
            }
            sources.push(wire.freeze());
        }

        let mut parities = Vec::with_capacity(m);
        if m > 0 {
            let mut src_slices: [&[u8]; MAX_SOURCE_SYMBOLS] = [&[]; MAX_SOURCE_SYMBOLS];
            for (j, src_wire) in sources.iter().enumerate() {
                src_slices[j] = &src_wire[VIDEO_SYMBOL_HEADER_LEN..];
            }
            hdr.parity = true;
            hdr_bytes = hdr.encode();
            for p_idx in 0..m {
                hdr_bytes[36] = (k + p_idx) as u8;
                let mut wire = BytesMut::with_capacity(wire_len);
                wire.extend_from_slice(&hdr_bytes);
                wire.resize(wire_len, 0);
                encode_parity_symbol(&src_slices[..k], p_idx, &mut wire[VIDEO_SYMBOL_HEADER_LEN..])?;
                parities.push(wire.freeze());
            }
        }

        blocks.push(PacketizedBlock {
            block_id: block_idx as u8,
            total_blocks: total_blocks as u8,
            k: k as u8,
            m: m as u8,
            sym_len,
            sources,
            parities,
        });
    }
    debug_assert_eq!(offset, frame_len);
    Ok(blocks)
}

/// Flattens a frame's blocks into transmission order using intra-frame round-robin
/// interleaving across groups of up to `4` blocks (`block 0 sym 0, block 1 sym 0, ...`),
/// spreading Gilbert-Elliott burst losses across independent RS blocks with zero
/// cross-frame latency. Wire `tx_seq` is left as `0` and stamped right before
/// `send_datagram()` so scheduler drops or reordering never create phantom sequence gaps.
pub fn interleave_frame_packets(blocks: &[PacketizedBlock], streamer_id: u32) -> Vec<(bool, Bytes)> {
    let total_pkts: usize = blocks.iter().map(|b| b.sources.len() + b.parities.len()).sum();
    let mut out = Vec::with_capacity(total_pkts);
    for group in blocks.chunks(4) {
        let max_src = group.iter().map(|b| b.sources.len()).max().unwrap_or(0);
        for s in 0..max_src {
            for b in group {
                if let Some(pkt) = b.sources.get(s)
                    && let Ok(stamped) = VideoSymbolDatagram::restamp(pkt.clone(), streamer_id, b.m, false, 0)
                {
                    out.push((false, stamped));
                }
            }
        }
        let max_par = group.iter().map(|b| b.parities.len()).max().unwrap_or(0);
        for p in 0..max_par {
            for b in group {
                if let Some(pkt) = b.parities.get(p)
                    && let Ok(stamped) = VideoSymbolDatagram::restamp(pkt.clone(), streamer_id, b.m, false, 0)
                {
                    out.push((true, stamped));
                }
            }
        }
    }
    out
}

/// Receiver-side per-hop raw datagram loss & Gilbert-Elliott burst run-length estimator
/// driven by monotonic `tx_seq` numbers.
#[derive(Debug, Clone)]
pub struct HopLossEstimator {
    initialized: bool,
    max_seq: u32,
    /// Number of valid populated positions in `window_bits` (`0..=64`), preventing
    /// initial zero padding bits from being retired as phantom packet losses.
    window_filled: u8,
    /// Sliding 64-packet bitmap of received packets ending at `max_seq` (bit 0 = `max_seq`).
    window_bits: u64,
    /// Pending run of consecutive missing sequences retired out of the 64-bit reorder window.
    cur_loss_run: u32,
    interval_received: u64,
    interval_lost: u64,
    interval_bursts: u64,
    interval_burst_pkts: u64,
    /// Fast EWMA loss rate (`0.0..=1.0`).
    fast_loss: f64,
    /// Slow EWMA loss rate (`0.0..=1.0`).
    slow_loss: f64,
    /// Smoothed average consecutive loss burst length (`>= 1.0`).
    avg_burst: f64,
    last_clean_since: Option<Instant>,
    last_report: Instant,
}

impl Default for HopLossEstimator {
    fn default() -> Self {
        Self::new(Instant::now())
    }
}

impl HopLossEstimator {
    pub fn new(now: Instant) -> Self {
        Self {
            initialized: false,
            max_seq: 0,
            window_filled: 0,
            window_bits: 0,
            cur_loss_run: 0,
            interval_received: 0,
            interval_lost: 0,
            interval_bursts: 0,
            interval_burst_pkts: 0,
            fast_loss: 0.0,
            slow_loss: 0.0,
            avg_burst: 1.0,
            last_clean_since: Some(now),
            last_report: now,
        }
    }

    pub fn reset(&mut self, now: Instant) {
        *self = Self::new(now);
    }

    /// Records arrival of one datagram with per-hop sequence number `seq`.
    pub fn on_seq(&mut self, seq: u32) {
        if !self.initialized {
            self.initialized = true;
            self.max_seq = seq;
            self.window_filled = 1;
            self.window_bits = 1;
            return;
        }
        let delta = seq.wrapping_sub(self.max_seq) as i32;
        if delta > 0 {
            const REORDER_WINDOW: usize = 32;
            let shift = (delta as u32).min(128) as usize;
            // Retire oldest populated bits falling off the 32-packet reorder window so
            // mild UDP reordering (<32 pkts) is never miscounted as loss while reacting
            // 2x faster at 6-15 Mbps.
            for step in 0..shift {
                if (self.window_filled as usize) < REORDER_WINDOW {
                    self.window_filled += 1;
                } else {
                    let retired_pos = (REORDER_WINDOW - 1).saturating_sub(step);
                    let received = if step < REORDER_WINDOW {
                        ((self.window_bits >> retired_pos) & 1) != 0
                    } else {
                        false
                    };
                    self.retire_bit(received);
                }
            }
            if shift >= REORDER_WINDOW {
                self.window_bits = 1;
            } else {
                self.window_bits = ((self.window_bits << shift) | 1) & ((1u64 << REORDER_WINDOW) - 1);
            }
            self.max_seq = seq;
        } else if delta <= 0 {
            let age = (-delta) as usize;
            if age < 32 {
                self.window_bits |= 1u64 << age;
            }
        }
    }

    fn retire_bit(&mut self, received: bool) {
        if received {
            self.interval_received += 1;
            if self.cur_loss_run > 0 {
                self.interval_bursts += 1;
                self.interval_burst_pkts += u64::from(self.cur_loss_run);
                self.cur_loss_run = 0;
            }
        } else {
            self.interval_lost += 1;
            self.cur_loss_run = self.cur_loss_run.saturating_add(1);
        }
    }

    /// Samples the estimator every `>= 100 ms`, returning `Some((loss_ppm, avg_burst_x100))`
    /// when a fresh feedback report is due.
    pub fn maybe_sample(&mut self, now: Instant, min_interval: Duration) -> Option<(u32, u16)> {
        if now.saturating_duration_since(self.last_report) < min_interval {
            return None;
        }
        self.last_report = now;
        let total = self.interval_received + self.interval_lost;
        if total >= 8 {
            let inst_loss = (self.interval_lost as f64 / total as f64).clamp(0.0, 1.0);
            // React quickly upward on loss spikes; decay smoothly downward with faster
            // clean recovery so transient shallow-buffer tail-drop spikes clear promptly.
            if inst_loss > self.fast_loss {
                self.fast_loss = self.fast_loss * 0.40 + inst_loss * 0.60;
            } else {
                self.fast_loss = self.fast_loss * 0.72 + inst_loss * 0.28;
            }
            let slow_keep = if self.interval_lost == 0 { 0.78 } else { 0.85 };
            self.slow_loss = self.slow_loss * slow_keep + inst_loss * (1.0 - slow_keep);

            if self.interval_bursts > 0 {
                let inst_burst = (self.interval_burst_pkts as f64 / self.interval_bursts as f64).clamp(1.0, 16.0);
                self.avg_burst = self.avg_burst * 0.60 + inst_burst * 0.40;
            } else if self.interval_lost == 0 {
                self.avg_burst = (self.avg_burst * 0.80 + 1.0 * 0.20).max(1.0);
            }

            if self.interval_lost == 0 {
                let since = *self.last_clean_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= Duration::from_millis(1200) {
                    self.fast_loss = 0.0;
                    self.slow_loss = 0.0;
                    self.avg_burst = 1.0;
                }
            } else {
                self.last_clean_since = None;
            }

            self.interval_received = 0;
            self.interval_lost = 0;
            self.interval_bursts = 0;
            self.interval_burst_pkts = 0;
        }

        let reported_loss = self.fast_loss.max(self.slow_loss);
        let loss_ppm = (reported_loss * 1_000_000.0).round().clamp(0.0, 1_000_000.0) as u32;
        let burst_x100 = (self.avg_burst * 100.0).round().clamp(100.0, 3200.0) as u16;
        Some((loss_ppm, burst_x100))
    }

    pub fn loss_rate(&self) -> f64 {
        self.fast_loss.max(self.slow_loss)
    }

    pub fn avg_burst(&self) -> f64 {
        self.avg_burst
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_symbol_nack_and_feedback_headers_roundtrip() {
        let hdr = VideoSymbolHeader {
            streamer_id: 7,
            share_id: 99,
            gop_id: 12,
            frame_id: 345,
            timestamp_us: 1_234_567_890,
            frame_len: 75_000,
            block_id: 1,
            total_blocks: 3,
            symbol_id: 24,
            k: 24,
            m: 5,
            fps: 60,
            width: 2560,
            height: 1440,
            tx_seq: 8888,
            codec: VideoCodec::Av1,
            color_flags: crate::COLOR_BT709,
            keyframe: true,
            parity: true,
            repair: false,
            discardable: false,
        };
        let pkt = VideoSymbolDatagram {
            header: hdr,
            payload: Bytes::from(vec![0xAB; VIDEO_SYMBOL_BYTES]),
        };
        let wire = pkt.encode().unwrap();
        assert_eq!(wire.len(), MAX_VIDEO_DATAGRAM);
        assert!(wire.len() <= 1162, "must fit under 1200-byte QUIC minimum MTU");

        let decoded = VideoSymbolDatagram::decode(wire.clone()).unwrap();
        assert_eq!(decoded, pkt);

        let restamped = VideoSymbolDatagram::restamp(wire, 42, 7, true, 9999).unwrap();
        let d2 = VideoSymbolDatagram::decode(restamped).unwrap();
        assert_eq!(d2.header.streamer_id, 42);
        assert_eq!(d2.header.m, 7);
        assert!(d2.header.repair);
        assert_eq!(d2.header.tx_seq, 9999);

        let nack = NackDatagram {
            keyframe: true,
            streamer_id: 7,
            share_id: 99,
            frame_id: 345,
            block_id: 1,
            k: 24,
            missing_bitmap: 0b1010_0101,
            remaining_deadline_ms: 85,
        };
        assert_eq!(NackDatagram::decode(&nack.encode()).unwrap(), nack);

        let fb = LinkFeedbackDatagram {
            streamer_id: 7,
            share_id: 99,
            raw_loss_ppm: 31_500,
            avg_burst_x100: 245,
            fec_recovered: 120,
            fec_unrecovered: 2,
        };
        assert_eq!(LinkFeedbackDatagram::decode(&fb.encode()).unwrap(), fb);
    }

    #[test]
    fn packetize_and_interleave_preserves_exact_frame_bytes() {
        let frame_data: Vec<u8> = (0..120_123usize).map(|i| ((i * 29 + 7) & 0xff) as u8).collect();
        let meta = FramePacketizeMeta {
            streamer_id: 3,
            share_id: 11,
            gop_id: 1,
            frame_id: 5,
            timestamp_us: 100_000,
            codec: VideoCodec::Av1,
            color_flags: crate::COLOR_BT709,
            width: 1920,
            height: 1080,
            fps: 60,
            keyframe: true,
        };
        let blocks = packetize_frame(meta, &frame_data, |k, _, _| (k / 4).max(1)).unwrap();
        assert_eq!(blocks.len(), 4);
        let interleaved = interleave_frame_packets(&blocks, 3);
        assert_eq!(
            interleaved.len(),
            blocks.iter().map(|b| b.sources.len() + b.parities.len()).sum::<usize>()
        );

        // Verify first 4 packets belong to blocks 0, 1, 2, 3 (4-way interleaving).
        let first_blocks: Vec<u8> = interleaved[..4]
            .iter()
            .map(|(_, b)| VideoSymbolHeader::decode(b).unwrap().block_id)
            .collect();
        assert_eq!(first_blocks, vec![0, 1, 2, 3]);

        // Under GE burst loss (avg_burst >= 1.5), medium 24 KB P-frame (>=20 sym) splits into 2 blocks
        // instead of 1, spreading consecutive bursts across independent RS blocks without tiny-k tax.
        let med = vec![0x5Au8; 24_000];
        assert_eq!(plan_frame_blocks_for_burst(med.len(), 1.0).unwrap().0, 1);
        assert_eq!(plan_frame_blocks_for_burst(med.len(), 2.5).unwrap().0, 2);
        let med_blocks = packetize_frame_for_burst(meta, &med, 2.5, |k, _, _| (k / 3).max(1)).unwrap();
        assert_eq!(med_blocks.len(), 2);
        let med_interleaved = interleave_frame_packets(&med_blocks, 3);
        let b0 = VideoSymbolHeader::decode(&med_interleaved[0].1).unwrap().block_id;
        let b1 = VideoSymbolHeader::decode(&med_interleaved[1].1).unwrap().block_id;
        assert_eq!((b0, b1), (0, 1));
    }

    #[test]
    fn hop_loss_estimator_detects_burst_length_and_clears_after_clean_window() {
        let mut now = Instant::now();
        let mut est = HopLossEstimator::new(now);
        // Simulate 400 packets with 3-packet bursts every 50 packets (~6% loss, L=3.0).
        for seq in 1..=400u32 {
            let rem = seq % 50;
            if rem == 10 || rem == 11 || rem == 12 {
                continue;
            }
            est.on_seq(seq);
        }
        now += Duration::from_millis(120);
        let (loss_ppm, burst_x100) = est.maybe_sample(now, Duration::from_millis(100)).unwrap();
        assert!(
            (25_000..=90_000).contains(&loss_ppm),
            "expected ~6% loss_ppm, got {loss_ppm}"
        );
        assert!(
            (180..=320).contains(&burst_x100),
            "expected avg_burst ~2.5-3.0, got {burst_x100}"
        );

        // 2.2s of clean traffic resets loss to 0.
        for step in 0..23u32 {
            for i in 0..20u32 {
                est.on_seq(401 + step * 20 + i);
            }
            now += Duration::from_millis(100);
            let _ = est.maybe_sample(now, Duration::from_millis(100));
        }
        assert_eq!(est.loss_rate(), 0.0);
    }
}
