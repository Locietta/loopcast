//! Minimal H.264 Annex-B handling for access units coming out of the encoder.

pub const NAL_IDR: u8 = 5;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;

/// Byte ranges of NAL unit payloads (without start codes) in an Annex-B buffer.
pub fn nal_units(data: &[u8]) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &(_, payload)) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map_or(data.len(), |&(sc, _)| sc);
        // A 4-byte start code leaves a trailing zero on the previous unit.
        while end > payload && data[end - 1] == 0 {
            end -= 1;
        }
        if end > payload {
            out.push((payload, end));
        }
    }
    out
}

pub fn nal_type(byte: u8) -> u8 {
    byte & 0x1f
}

/// Normalises encoder output for Annex B transport: drops access-unit delimiters, and makes
/// sure every IDR is preceded by SPS/PPS (cached from earlier output).
#[derive(Default)]
pub struct AnnexBFixer {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

pub struct FixedAu {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

impl AnnexBFixer {
    pub fn set_sequence_header(&mut self, header: &[u8]) {
        for (s, e) in nal_units(header) {
            match nal_type(header[s]) {
                NAL_SPS => self.sps = Some(header[s..e].to_vec()),
                NAL_PPS => self.pps = Some(header[s..e].to_vec()),
                _ => {}
            }
        }
    }

    pub fn fix(&mut self, au: &[u8]) -> FixedAu {
        self.fix_with_hint(au, false)
    }

    pub(crate) fn fix_with_hint(&mut self, au: &[u8], clean_point: bool) -> FixedAu {
        let units = nal_units(au);
        let mut keyframe = clean_point;
        for &(s, e) in &units {
            match nal_type(au[s]) {
                NAL_SPS => {
                    self.sps = Some(au[s..e].to_vec());
                }
                NAL_PPS => {
                    self.pps = Some(au[s..e].to_vec());
                }
                NAL_IDR => keyframe = true,
                _ => {}
            }
        }
        let mut out = Vec::with_capacity(au.len() + 64);
        let mut push = |nal: &[u8]| {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        };
        // Replace inline headers only when the entire ordered prefix is available.
        let complete = if keyframe && let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
            push(sps);
            push(pps);
            true
        } else {
            false
        };
        for &(s, e) in &units {
            let kind = nal_type(au[s]);
            if kind != NAL_AUD && !(complete && matches!(kind, NAL_SPS | NAL_PPS)) {
                push(&au[s..e]);
            }
        }
        FixedAu { data: out, keyframe }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_cache_is_not_injected_and_partial_inline_sets_are_ordered() {
        let mut f = AnnexBFixer::default();
        f.set_sequence_header(&[0, 0, 1, 0x68, 2]);
        assert_eq!(f.fix(&[0, 0, 1, 0x65, 3]).data, [0, 0, 0, 1, 0x65, 3]);
        assert_eq!(
            f.fix(&[0, 0, 1, 0x67, 1, 0, 0, 1, 0x65, 3]).data,
            [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3]
        );
    }

    #[test]
    fn splits_and_inserts_parameter_sets() {
        let mut f = AnnexBFixer::default();
        let first = [
            0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9, 9,
        ];
        let a = f.fix(&first);
        assert!(a.keyframe);
        assert_eq!(
            a.data,
            [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9]
        );

        let idr_only = [0, 0, 1, 0x65, 7];
        let b = f.fix(&idr_only);
        assert!(b.keyframe);
        assert_eq!(
            b.data,
            [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 7]
        );

        let p = f.fix(&[0, 0, 0, 1, 0x41, 5]);
        assert!(!p.keyframe);
        assert_eq!(p.data, [0, 0, 0, 1, 0x41, 5]);
    }
}
