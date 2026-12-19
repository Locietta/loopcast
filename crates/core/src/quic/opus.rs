//! Opus at 48 kHz, with bounded datagram reordering and loss concealment.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, ensure};
use rusty_opus::{Application, OpusDecoder, OpusEncoder, SignalType};

pub const SAMPLE_RATE: i32 = 48_000;
/// 10 ms at 48 kHz.
pub const FRAME_SAMPLES: usize = 480;
const MAX_PACKET_BYTES: usize = 1276;
/// Number of trailing all-zero 10 ms frames encoded before suppressing packets,
/// allowing the encoder/decoder filter state to decay cleanly without clicks.
const SILENCE_TAIL_FRAMES: u8 = 5;

pub struct OpusAudioEncoder {
    encoder: OpusEncoder,
    channels: usize,
    pcm_f32: Vec<f32>,
    buffered: usize,
    buf: Vec<u8>,
    silent_streak: u8,
}

impl OpusAudioEncoder {
    /// 48 kHz mono VoIP encoder (32 kbps VBR, DTX + in-band FEC).
    pub fn voice() -> Result<Self> {
        let mut encoder = OpusEncoder::new(SAMPLE_RATE, 1, Application::Voip)
            .map_err(|e| anyhow!("init Opus voice encoder: {e:?}"))?;
        encoder.bitrate_bps = 32_000;
        encoder.use_cbr = false;
        encoder.use_dtx = true;
        encoder.use_inband_fec = true;
        encoder.packet_loss_perc = 5;
        encoder.complexity = 5;
        encoder.signal_type = Some(SignalType::Voice);
        Ok(Self {
            encoder,
            channels: 1,
            pcm_f32: vec![0.0; FRAME_SAMPLES],
            buf: vec![0u8; MAX_PACKET_BYTES],
            silent_streak: SILENCE_TAIL_FRAMES,
            buffered: 0,
        })
    }

    /// 48 kHz stereo audio encoder for shared desktop/game sound (96 kbps VBR, in-band FEC).
    pub fn screen_audio() -> Result<Self> {
        Self::screen_audio_with_frame_ms(10)
    }

    pub fn screen_audio_with_frame_ms(ms: u8) -> Result<Self> {
        ensure!(matches!(ms, 10 | 20), "expected 10 or 20 ms Opus frames");
        let mut encoder = OpusEncoder::new(SAMPLE_RATE, 2, Application::Audio)
            .map_err(|e| anyhow!("init Opus screen audio encoder: {e:?}"))?;
        encoder.bitrate_bps = 96_000;
        encoder.use_cbr = false;
        encoder.use_dtx = false;
        encoder.use_inband_fec = true;
        encoder.packet_loss_perc = 3;
        encoder.complexity = 5;
        encoder.signal_type = Some(SignalType::Music);
        Ok(Self {
            encoder,
            channels: 2,
            pcm_f32: vec![0.0; FRAME_SAMPLES * 2 * usize::from(ms / 10)],
            buf: vec![0u8; MAX_PACKET_BYTES],
            silent_streak: SILENCE_TAIL_FRAMES,
            buffered: 0,
        })
    }

    /// Accept a complete frame or accumulate two 10 ms capture chunks for 20 ms mode.
    pub fn encode_frame(&mut self, pcm: &[i16]) -> Result<Option<Vec<u8>>> {
        let end = self.buffered + pcm.len();
        ensure!(
            end <= self.pcm_f32.len()
                && (pcm.len() == FRAME_SAMPLES * self.channels || pcm.len() == self.pcm_f32.len()),
            "invalid Opus frame length"
        );
        for (dst, &src) in self.pcm_f32[self.buffered..end].iter_mut().zip(pcm) {
            *dst = f32::from(src) * (1.0 / 32_768.0);
        }
        if end < self.pcm_f32.len() {
            self.buffered = end;
            return Ok(None);
        }
        self.buffered = 0;
        if self.pcm_f32.iter().all(|&s| s == 0.0) {
            if self.silent_streak >= SILENCE_TAIL_FRAMES {
                return Ok(None);
            }
            self.silent_streak += 1;
        } else {
            self.silent_streak = 0;
        }
        let len = self
            .encoder
            .encode(&self.pcm_f32, self.pcm_f32.len() / self.channels, &mut self.buf)
            .map_err(|e| anyhow!("Opus encode failed: {e:?}"))?;
        // 1-2 byte TOC-only packets indicate DTX comfort silence; omit on wire.
        if len <= 2 {
            return Ok(None);
        }
        Ok(Some(self.buf[..len].to_vec()))
    }
}

const MAX_HOLD: Duration = Duration::from_millis(60);
const MAX_PLC: u16 = 3;

/// Sequence comparisons use wrapping distance from the next expected packet.
pub struct OpusAudioDecoder {
    decoder: OpusDecoder,
    channels: usize,
    next_expected_seq: Option<u16>,
    pending: BTreeMap<u16, (Instant, u32, Vec<u8>)>,
    pub(super) last_timestamp_ms: u32,
    frame_samples: usize,
    scratch: Vec<f32>,
}

impl OpusAudioDecoder {
    pub fn new(channels: u8) -> Result<Self> {
        ensure!(
            channels == 1 || channels == 2,
            "unsupported Opus channel count {channels}"
        );
        let count = usize::from(channels);
        let decoder = OpusDecoder::new(SAMPLE_RATE, count).map_err(|e| anyhow!("init Opus decoder: {e:?}"))?;
        Ok(Self {
            decoder,
            channels: count,
            next_expected_seq: None,
            pending: BTreeMap::new(),
            last_timestamp_ms: 0,
            frame_samples: FRAME_SAMPLES,
            scratch: vec![0.0; FRAME_SAMPLES * 2 * count],
        })
    }

    pub fn channels(&self) -> u8 {
        self.channels as u8
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn decode_to_stereo(&mut self, seq: u16, packet: &[u8]) -> Result<Vec<i16>> {
        self.decode_timestamped(seq, 0, packet)
    }

    pub(super) fn decode_timestamped(&mut self, seq: u16, timestamp_ms: u32, packet: &[u8]) -> Result<Vec<i16>> {
        ensure!(!packet.is_empty(), "empty Opus packet");
        let expected = *self.next_expected_seq.get_or_insert(seq);
        if seq.wrapping_sub(expected) >= 0x8000 || self.pending.contains_key(&seq) {
            return Ok(Vec::new());
        }
        // In-order fast path: decode directly without allocating/cloning into `pending`.
        if seq == expected && self.pending.is_empty() {
            self.next_expected_seq = Some(seq.wrapping_add(1));
            let samples = self
                .decoder
                .decode(packet, FRAME_SAMPLES * 2, &mut self.scratch)
                .map_err(|e| anyhow!("Opus decode failed: {e:?}"))?;
            ensure!(matches!(samples, 480 | 960), "invalid Opus frame duration");
            self.frame_samples = samples;
            self.last_timestamp_ms = timestamp_ms;
            let mut out = Vec::with_capacity(samples * 2);
            append_f32_as_stereo(&self.scratch[..samples * self.channels], self.channels, &mut out);
            return Ok(out);
        }
        let now = Instant::now();
        self.pending.insert(seq, (now, timestamp_ms, packet.to_vec()));
        self.drain_ready(now)
    }

    /// Called by the receiver timer as well as on arrival so a final packet
    /// after a gap cannot sit in the buffer throughout a silence interval.
    pub(super) fn drain_ready(&mut self, now: Instant) -> Result<Vec<i16>> {
        let mut out = Vec::new();
        while let Some(expected) = self.next_expected_seq {
            let Some(gap) = self.pending.keys().map(|seq| seq.wrapping_sub(expected)).min() else {
                break;
            };
            let window = (6 * FRAME_SAMPLES / self.frame_samples) as u16;
            if gap > 0
                && self.pending.iter().all(|(seq, (at, _, _))| {
                    seq.wrapping_sub(expected) < window && now.saturating_duration_since(*at) < MAX_HOLD
                })
            {
                break;
            }
            let seq = expected.wrapping_add(gap);
            let (_, timestamp_ms, packet) = self.pending.remove(&seq).unwrap();
            self.next_expected_seq = Some(seq.wrapping_add(1));
            // Larger gaps resync directly at the next real packet.
            if gap <= MAX_PLC {
                for _ in 0..gap {
                    let samples = if gap == 1 {
                        // CELT-only packets have no in-band FEC and use PLC.
                        self.decoder
                            .decode_fec(&packet, self.frame_samples, &mut self.scratch)
                            .or_else(|_| self.decoder.decode(&[], self.frame_samples, &mut self.scratch))
                    } else {
                        self.decoder.decode(&[], self.frame_samples, &mut self.scratch)
                    }
                    .map_err(|e| anyhow!("Opus concealment failed: {e:?}"))?;
                    append_f32_as_stereo(&self.scratch[..samples * self.channels], self.channels, &mut out);
                }
            }
            let samples = self
                .decoder
                .decode(&packet, FRAME_SAMPLES * 2, &mut self.scratch)
                .map_err(|e| anyhow!("Opus decode failed: {e:?}"))?;
            ensure!(matches!(samples, 480 | 960), "invalid Opus frame duration");
            self.frame_samples = samples;
            self.last_timestamp_ms = timestamp_ms;
            append_f32_as_stereo(&self.scratch[..samples * self.channels], self.channels, &mut out);
        }
        Ok(out)
    }
}

fn append_f32_as_stereo(pcm: &[f32], channels: usize, out: &mut Vec<i16>) {
    let to_i16 = |s: f32| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
    if channels == 2 {
        out.reserve(pcm.len());
        for &s in pcm {
            out.push(to_i16(s));
        }
    } else {
        out.reserve(pcm.len() * 2);
        for &s in pcm {
            let v = to_i16(s);
            out.push(v);
            out.push(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_and_screen_opus_roundtrip_within_bitrate_budget() {
        let mut voice_enc = OpusAudioEncoder::voice().unwrap();
        let mut voice_dec = OpusAudioDecoder::new(1).unwrap();
        let mut total_voice_bytes = 0usize;
        let mut last_stereo = Vec::new();
        for frame_idx in 0..20u16 {
            let mono: Vec<i16> = (0..FRAME_SAMPLES)
                .map(|i| {
                    let t = (frame_idx as usize * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                    ((t * 440.0 * std::f32::consts::TAU).sin() * 16_000.0) as i16
                })
                .collect();
            let pkt = voice_enc.encode_frame(&mono).unwrap().expect("active speech packet");
            total_voice_bytes += pkt.len();
            last_stereo = voice_dec.decode_to_stereo(frame_idx, &pkt).unwrap();
            assert_eq!(last_stereo.len(), FRAME_SAMPLES * 2);
        }
        let avg_voice = total_voice_bytes / 20;
        // Opus at 32 kbps should average roughly 40-70 bytes.
        assert!(avg_voice < 100, "avg voice packet {avg_voice} bytes too large");
        let peak = last_stereo.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 8_000, "decoded voice signal too quiet (peak={peak})");

        // Silence suppression after the brief decay tail.
        let silence = vec![0i16; FRAME_SAMPLES];
        let mut suppressed = false;
        for _ in 0..10 {
            if voice_enc.encode_frame(&silence).unwrap().is_none() {
                suppressed = true;
                break;
            }
        }
        assert!(suppressed, "expected DTX/silence suppression");

        // Stereo screen audio at 96 kbps.
        let mut screen_enc = OpusAudioEncoder::screen_audio().unwrap();
        let mut screen_dec = OpusAudioDecoder::new(2).unwrap();
        let mut total_screen_bytes = 0usize;
        for frame_idx in 0..20u16 {
            let mut stereo = Vec::with_capacity(FRAME_SAMPLES * 2);
            for i in 0..FRAME_SAMPLES {
                let t = (frame_idx as usize * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                let l = ((t * 440.0 * std::f32::consts::TAU).sin() * 14_000.0) as i16;
                let r = ((t * 660.0 * std::f32::consts::TAU).sin() * 12_000.0) as i16;
                stereo.push(l);
                stereo.push(r);
            }
            let pkt = screen_enc.encode_frame(&stereo).unwrap().expect("active screen packet");
            total_screen_bytes += pkt.len();
            let decoded = screen_dec.decode_to_stereo(frame_idx, &pkt).unwrap();
            assert_eq!(decoded.len(), FRAME_SAMPLES * 2);
        }
        let avg_screen = total_screen_bytes / 20;
        assert!(
            avg_screen < 200,
            "avg stereo screen packet {avg_screen} bytes too large"
        );

        // Single-packet loss triggers FEC/PLC recovery (2 frames returned).
        let mut stereo = Vec::with_capacity(FRAME_SAMPLES * 2);
        for i in 0..FRAME_SAMPLES {
            let t = i as f32 / SAMPLE_RATE as f32;
            let s = ((t * 500.0 * std::f32::consts::TAU).sin() * 12_000.0) as i16;
            stereo.push(s);
            stereo.push(s);
        }
        let pkt = screen_enc.encode_frame(&stereo).unwrap().unwrap();
        assert!(screen_dec.decode_to_stereo(21, &pkt).unwrap().is_empty());
        let recovered = screen_dec.drain_ready(Instant::now() + MAX_HOLD).unwrap();
        assert_eq!(recovered.len(), FRAME_SAMPLES * 4);
    }

    fn packet() -> Vec<u8> {
        OpusAudioEncoder::voice()
            .unwrap()
            .encode_frame(&[8000; FRAME_SAMPLES])
            .unwrap()
            .unwrap()
    }

    #[test]
    fn playout_timestamp_tracks_decoded_tail_after_reordering_and_timer_drain() {
        let pkt = packet();
        let mut dec = OpusAudioDecoder::new(1).unwrap();
        dec.decode_timestamped(1, 10, &pkt).unwrap();
        dec.decode_timestamped(3, 30, &pkt).unwrap();
        assert_eq!(dec.last_timestamp_ms, 10);
        dec.decode_timestamped(2, 20, &pkt).unwrap();
        assert_eq!(dec.last_timestamp_ms, 30);
        dec.decode_timestamped(5, 50, &pkt).unwrap();
        dec.drain_ready(Instant::now() + MAX_HOLD).unwrap();
        assert_eq!(dec.last_timestamp_ms, 50);
    }

    #[test]
    fn reorders_across_wrap_and_drops_duplicates_and_late_packets() {
        let pkt = packet();
        let mut dec = OpusAudioDecoder::new(1).unwrap();
        assert_eq!(dec.decode_to_stereo(u16::MAX - 1, &pkt).unwrap().len(), 960);
        for seq in [0, 0, u16::MAX - 1] {
            assert!(dec.decode_to_stereo(seq, &pkt).unwrap().is_empty());
        }
        assert_eq!(dec.decode_to_stereo(u16::MAX, &pkt).unwrap().len(), 1920);
        assert!(dec.decode_to_stereo(0, &pkt).unwrap().is_empty());
        assert_eq!(dec.next_expected_seq, Some(1));
        assert_eq!(dec.decode_to_stereo(1, &pkt).unwrap().len(), 960);
    }

    #[test]
    fn conceals_two_or_three_packets_after_deadline_and_resyncs_large_gaps() {
        let pkt = packet();
        for gap in [2, 3] {
            let mut dec = OpusAudioDecoder::new(1).unwrap();
            dec.decode_to_stereo(0, &pkt).unwrap();
            assert!(dec.decode_to_stereo(gap + 1, &pkt).unwrap().is_empty());
            let pcm = dec.drain_ready(Instant::now() + MAX_HOLD).unwrap();
            assert_eq!(pcm.len(), 960 * usize::from(gap + 1));
            assert_eq!(dec.decode_to_stereo(1000, &pkt).unwrap().len(), 960);
            assert_eq!(dec.next_expected_seq, Some(1001));
        }
    }

    #[test]
    fn stereo_twenty_ms_accepts_ten_ms_chunks() {
        let mut enc = OpusAudioEncoder::screen_audio_with_frame_ms(20).unwrap();
        let chunk = [5000; FRAME_SAMPLES * 2];
        assert!(enc.encode_frame(&chunk).unwrap().is_none());
        let pkt = enc.encode_frame(&chunk).unwrap().unwrap();
        let mut dec = OpusAudioDecoder::new(2).unwrap();
        assert_eq!(dec.decode_to_stereo(0, &pkt).unwrap().len(), 1920);
        assert!(OpusAudioEncoder::screen_audio_with_frame_ms(15).is_err());
    }

    #[test]
    fn in_order_fast_path_leaves_pending_empty() {
        let pkt = packet();
        let mut dec = OpusAudioDecoder::new(1).unwrap();
        assert!(!dec.has_pending());
        assert_eq!(dec.decode_timestamped(0, 10, &pkt).unwrap().len(), 960);
        assert!(!dec.has_pending());
        assert_eq!(dec.last_timestamp_ms, 10);
        // Out-of-order packet enters pending until the missing seq arrives.
        assert!(dec.decode_timestamped(2, 30, &pkt).unwrap().is_empty());
        assert!(dec.has_pending());
        assert_eq!(dec.decode_timestamped(1, 20, &pkt).unwrap().len(), 1920);
        assert!(!dec.has_pending());
        assert_eq!(dec.last_timestamp_ms, 30);
    }
}
