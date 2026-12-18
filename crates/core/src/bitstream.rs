//! Multi-codec bitstream normalization for H.264, HEVC (Annex-B), and AV1 (OBU).
//!
//! Ensures every keyframe carries its inline parameter sets / sequence header so
//! late-joining viewers and post-reset GOP streams can start decoding immediately.

use loopcast_proto::VideoCodec;

use crate::h264::{AnnexBFixer, FixedAu, nal_units};

// HEVC (ITU-T H.265) NAL unit types (6-bit field `(header[0] >> 1) & 0x3f`).
const HEVC_NAL_BLA_W_LP: u8 = 16;
const HEVC_NAL_CRA_NUT: u8 = 21;
const HEVC_NAL_VPS: u8 = 32;
const HEVC_NAL_SPS: u8 = 33;
const HEVC_NAL_PPS: u8 = 34;
const HEVC_NAL_AUD: u8 = 35;

// AV1 OBU types (4-bit field `(header >> 3) & 0x0f`).
const AV1_OBU_SEQUENCE_HEADER: u8 = 1;
const AV1_OBU_TEMPORAL_DELIMITER: u8 = 2;

/// Codec-aware access unit normalizer.
pub enum BitstreamFixer {
    H264(AnnexBFixer),
    Hevc(HevcFixer),
    Av1(Av1Fixer),
}

impl BitstreamFixer {
    pub fn new(codec: VideoCodec) -> Self {
        match codec {
            VideoCodec::H264 => Self::H264(AnnexBFixer::default()),
            VideoCodec::Hevc => Self::Hevc(HevcFixer::default()),
            VideoCodec::Av1 => Self::Av1(Av1Fixer::default()),
        }
    }

    pub fn set_sequence_header(&mut self, header: &[u8]) {
        match self {
            Self::H264(f) => f.set_sequence_header(header),
            Self::Hevc(f) => f.set_sequence_header(header),
            Self::Av1(f) => f.set_sequence_header(header),
        }
    }

    pub fn fix(&mut self, au: &[u8], clean_point: bool) -> FixedAu {
        match self {
            Self::H264(f) => f.fix_with_hint(au, clean_point),
            Self::Hevc(f) => f.fix(au, clean_point),
            Self::Av1(f) => f.fix(au, clean_point),
        }
    }
}

fn hevc_nal_type(byte: u8) -> u8 {
    (byte >> 1) & 0x3f
}

/// HEVC Annex-B normalizer: caches VPS/SPS/PPS, injects missing parameter sets
/// ahead of every IRAP/keyframe, and drops AUD units.
#[derive(Default)]
pub struct HevcFixer {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl HevcFixer {
    pub fn set_sequence_header(&mut self, header: &[u8]) {
        for (s, e) in nal_units(header) {
            match hevc_nal_type(header[s]) {
                HEVC_NAL_VPS => self.vps = Some(header[s..e].to_vec()),
                HEVC_NAL_SPS => self.sps = Some(header[s..e].to_vec()),
                HEVC_NAL_PPS => self.pps = Some(header[s..e].to_vec()),
                _ => {}
            }
        }
    }

    pub fn fix(&mut self, au: &[u8], clean_point: bool) -> FixedAu {
        let units = nal_units(au);
        let mut keyframe = clean_point;
        for &(s, e) in &units {
            let t = hevc_nal_type(au[s]);
            match t {
                HEVC_NAL_VPS => {
                    self.vps = Some(au[s..e].to_vec());
                }
                HEVC_NAL_SPS => {
                    self.sps = Some(au[s..e].to_vec());
                }
                HEVC_NAL_PPS => {
                    self.pps = Some(au[s..e].to_vec());
                }
                HEVC_NAL_BLA_W_LP..=HEVC_NAL_CRA_NUT => keyframe = true,
                _ => {}
            }
        }
        let mut out = Vec::with_capacity(au.len() + 96);
        let mut push = |nal: &[u8]| {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        };
        // Replace inline headers only when the entire ordered prefix is available.
        let complete = if keyframe && let (Some(vps), Some(sps), Some(pps)) = (&self.vps, &self.sps, &self.pps) {
            push(vps);
            push(sps);
            push(pps);
            true
        } else {
            false
        };
        for &(s, e) in &units {
            let kind = hevc_nal_type(au[s]);
            if kind != HEVC_NAL_AUD && !(complete && matches!(kind, HEVC_NAL_VPS | HEVC_NAL_SPS | HEVC_NAL_PPS)) {
                push(&au[s..e]);
            }
        }
        FixedAu { data: out, keyframe }
    }
}

/// Decodes an AV1 LEB128 unsigned integer, returning `(value, bytes_consumed)`.
fn read_leb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut value: usize = 0;
    for (i, &byte) in data.iter().take(8).enumerate() {
        value |= ((byte & 0x7f) as usize) << (i * 7);
        if (byte & 0x80) == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// Scans length-delimited AV1 OBUs, returning `(obu_type, start, end)` slices.
pub fn av1_obus(data: &[u8]) -> Vec<(u8, usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let start = i;
        let hdr = data[i];
        i += 1;
        let obu_type = (hdr >> 3) & 0x0f;
        let has_extension = (hdr & 0x04) != 0;
        let has_size = (hdr & 0x02) != 0;
        if has_extension {
            if i >= data.len() {
                break;
            }
            i += 1;
        }
        let end = if has_size {
            let Some((size, consumed)) = read_leb128(&data[i..]) else {
                break;
            };
            i += consumed;
            if size > data.len() - i {
                break;
            }
            let end = i + size;
            i = end;
            end
        } else {
            let end = data.len();
            i = end;
            end
        };
        out.push((obu_type, start, end));
    }
    out
}

/// AV1 OBU normalizer: caches `OBU_SEQUENCE_HEADER` and guarantees every
/// keyframe carries one at the front (after any temporal delimiter).
#[derive(Default)]
pub struct Av1Fixer {
    seq_header: Option<Vec<u8>>,
}

impl Av1Fixer {
    pub fn set_sequence_header(&mut self, header: &[u8]) {
        for (obu_type, s, e) in av1_obus(header) {
            if obu_type == AV1_OBU_SEQUENCE_HEADER {
                self.seq_header = Some(header[s..e].to_vec());
                return;
            }
        }
    }

    pub fn fix(&mut self, au: &[u8], clean_point: bool) -> FixedAu {
        let obus = av1_obus(au);
        let mut has_seq = false;
        let mut has_td = false;
        let mut keyframe = clean_point;
        for &(obu_type, s, e) in &obus {
            if obu_type == AV1_OBU_SEQUENCE_HEADER {
                has_seq = true;
                self.seq_header = Some(au[s..e].to_vec());
            } else if obu_type == AV1_OBU_TEMPORAL_DELIMITER {
                has_td = s == 0;
            } else if matches!(obu_type, 3 | 6) {
                // OBU_FRAME_HEADER / OBU_FRAME: skip extension and leb128 size.
                let hdr = au[s];
                let mut payload = s + 1 + usize::from(hdr & 4 != 0);
                if hdr & 2 != 0 {
                    let Some((_, bytes)) = read_leb128(&au[payload..e]) else {
                        continue;
                    };
                    payload += bytes;
                }
                // MSB first: show_existing_frame = 0, frame_type = KEY_FRAME (00).
                keyframe |= payload < e && au[payload] & 0xe0 == 0;
            }
        }
        if !keyframe || has_seq || self.seq_header.is_none() {
            return FixedAu {
                data: au.to_vec(),
                keyframe,
            };
        }
        let seq = self.seq_header.as_ref().unwrap();
        let mut out = Vec::with_capacity(au.len() + seq.len() + 2);
        if has_td && let Some(&(_, s, e)) = obus.first() {
            out.extend_from_slice(&au[s..e]);
            out.extend_from_slice(seq);
            out.extend_from_slice(&au[e..]);
        } else {
            out.extend_from_slice(seq);
            out.extend_from_slice(au);
        }
        FixedAu { data: out, keyframe }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_only_injects_complete_ordered_sets() {
        let mut f = HevcFixer::default();
        f.set_sequence_header(&[0, 0, 1, 0x44, 3, 0, 0, 1, 0x40, 1]);
        assert_eq!(f.fix(&[0, 0, 1, 0x26, 9], false).data, [0, 0, 0, 1, 0x26, 9]);
        assert_eq!(
            f.fix(&[0, 0, 1, 0x42, 2, 0, 0, 1, 0x26, 9], false).data,
            [
                0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 2, 0, 0, 0, 1, 0x44, 3, 0, 0, 0, 1, 0x26, 9
            ]
        );
    }

    #[test]
    fn av1_requires_key_frame_bits_or_clean_point() {
        let mut f = Av1Fixer::default();
        assert!(!f.fix(&[0x0a, 1, 0, 0x32, 1, 0x30], false).keyframe);
        assert!(!f.fix(&[0x1a, 1, 0x80], false).keyframe);
        assert!(!f.fix(&[0x32, 2, 0], false).keyframe);
        assert!(f.fix(&[0x1e, 0, 1, 0x10], false).keyframe);
        assert!(f.fix(&[0x32, 1, 0x10], false).keyframe);
    }

    #[test]
    fn hevc_caches_and_injects_vps_sps_pps_before_idr() {
        let mut f = HevcFixer::default();
        // AUD (35<<1=0x46), VPS (32<<1=0x40), SPS (33<<1=0x42), PPS (34<<1=0x44), IDR_W_RADL (19<<1=0x26)
        let first = [
            0, 0, 0, 1, 0x46, 0x01, 0x50, 0, 0, 0, 1, 0x40, 0x01, 1, 0, 0, 0, 1, 0x42, 0x01, 2, 0, 0, 0, 1, 0x44, 0x01,
            3, 0, 0, 0, 1, 0x26, 0x01, 9,
        ];
        let a = f.fix(&first, false);
        assert!(a.keyframe);
        assert_eq!(
            a.data,
            [
                0, 0, 0, 1, 0x40, 0x01, 1, 0, 0, 0, 1, 0x42, 0x01, 2, 0, 0, 0, 1, 0x44, 0x01, 3, 0, 0, 0, 1, 0x26,
                0x01, 9,
            ]
        );

        let idr_only = [0, 0, 0, 1, 0x28, 0x01, 7]; // IDR_N_LP (20<<1 = 0x28)
        let b = f.fix(&idr_only, false);
        assert!(b.keyframe);
        assert_eq!(
            b.data,
            [
                0, 0, 0, 1, 0x40, 0x01, 1, 0, 0, 0, 1, 0x42, 0x01, 2, 0, 0, 0, 1, 0x44, 0x01, 3, 0, 0, 0, 1, 0x28,
                0x01, 7,
            ]
        );

        let trail = [0, 0, 0, 1, 0x02, 0x01, 5]; // TRAIL_R (1<<1 = 0x02)
        let c = f.fix(&trail, false);
        assert!(!c.keyframe);
        assert_eq!(c.data, trail);
    }

    #[test]
    fn av1_caches_and_prepends_sequence_header_on_clean_point() {
        let mut f = Av1Fixer::default();
        // TD OBU (type=2, has_size=1 -> 0x12, size=0), SeqHdr OBU (type=1, has_size=1 -> 0x0a, size=3),
        // Frame OBU (type=6, has_size=1 -> 0x32, size=2)
        let first = [0x12, 0x00, 0x0a, 0x03, 0xaa, 0xbb, 0xcc, 0x32, 0x02, 0x11, 0x22];
        let a = f.fix(&first, true);
        assert!(a.keyframe);
        assert_eq!(a.data, first);

        // Second clean point missing SeqHdr gets SeqHdr inserted right after TD.
        let second_key = [0x12, 0x00, 0x32, 0x02, 0x33, 0x44];
        let b = f.fix(&second_key, true);
        assert!(b.keyframe);
        assert_eq!(
            b.data,
            [0x12, 0x00, 0x0a, 0x03, 0xaa, 0xbb, 0xcc, 0x32, 0x02, 0x33, 0x44]
        );

        // Delta frame stays untouched.
        let delta = [0x12, 0x00, 0x32, 0x02, 0x55, 0x66];
        let c = f.fix(&delta, false);
        assert!(!c.keyframe);
        assert_eq!(c.data, delta);
    }
}
