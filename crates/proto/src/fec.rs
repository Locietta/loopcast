//! Pure-Rust GF(2^8) systematic Cauchy Reed-Solomon erasure coding and
//! adaptive redundancy calculation for Protocol v4 video datagrams.
//!
//! Field specification:
//! - Primitive polynomial: `0x11d` (`x^8 + x^4 + x^3 + x^2 + 1`)
//! - Generator: `0x02`
//! - Systematic Cauchy parity matrix: `C[i][j] = inv((k + i) ^ j)` for
//!   parity row `i in 0..m` and source column `j in 0..k` (`k + m <= 256`).
//!   Every square submatrix of a Cauchy matrix over GF(2^8) is guaranteed
//!   nonsingular, so any `k` received symbols out of `k + m` always recover
//!   all `k` source symbols without rank-deficiency failures.

use std::sync::OnceLock;

use anyhow::{Result, ensure};

/// Maximum source symbols per FEC block (`k <= 32` fits a `u32` NACK bitmap).
pub const MAX_SOURCE_SYMBOLS: usize = 32;

/// Maximum parity symbols per FEC block.
pub const MAX_PARITY_SYMBOLS: usize = 32;

struct GfTables {
    inv: [u8; 256],
    mul: [[u8; 256]; 256],
    /// Split-nibble multiplication tables for SIMD `pshufb` (`mul_lo[c][x] = c * x`,
    /// `mul_hi[c][x] = c * (x << 4)`). Fits in 8 KiB (L1D cache).
    mul_lo: [[u8; 16]; 256],
    mul_hi: [[u8; 16]; 256],
    /// Detected SIMD tier on x86_64: `2` = AVX2, `1` = SSSE3, `0` = scalar.
    simd_mode: u8,
}

fn gf_tables() -> &'static GfTables {
    static TABLES: OnceLock<GfTables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for i in 0..255usize {
            exp[i] = x as u8;
            exp[i + 255] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if (x & 0x100) != 0 {
                x ^= 0x11d;
            }
        }
        exp[510] = exp[0];
        exp[511] = exp[1];

        let mut inv = [0u8; 256];
        for a in 1..=255usize {
            inv[a] = exp[255 - log[a] as usize];
        }

        let mut mul = [[0u8; 256]; 256];
        let mut mul_lo = [[0u8; 16]; 256];
        let mut mul_hi = [[0u8; 16]; 256];
        for a in 1..=255usize {
            let la = log[a] as usize;
            let row = &mut mul[a];
            for b in 1..=255usize {
                row[b] = exp[la + log[b] as usize];
            }
            for n in 0..16usize {
                mul_lo[a][n] = row[n];
                mul_hi[a][n] = row[n << 4];
            }
        }

        #[cfg(target_arch = "x86_64")]
        let simd_mode = if std::arch::is_x86_feature_detected!("avx2") {
            2
        } else if std::arch::is_x86_feature_detected!("ssse3") {
            1
        } else {
            0
        };
        #[cfg(not(target_arch = "x86_64"))]
        let simd_mode = 0;

        GfTables {
            inv,
            mul,
            mul_lo,
            mul_hi,
            simd_mode,
        }
    })
}

#[inline]
fn gf_mul(t: &GfTables, a: u8, b: u8) -> u8 {
    t.mul[a as usize][b as usize]
}

#[inline]
fn gf_inv(t: &GfTables, a: u8) -> u8 {
    debug_assert!(a != 0, "division by zero in GF(2^8)");
    t.inv[a as usize]
}

#[inline]
fn xor_slices_scalar(dst: &mut [u8], src: &[u8]) {
    let (d_chunks, d_rem) = dst.as_chunks_mut::<8>();
    let (s_chunks, s_rem) = src.as_chunks::<8>();
    for (dc, sc) in d_chunks.iter_mut().zip(s_chunks.iter()) {
        let a = u64::from_ne_bytes(*dc);
        let b = u64::from_ne_bytes(*sc);
        *dc = (a ^ b).to_ne_bytes();
    }
    for (d, &s) in d_rem.iter_mut().zip(s_rem) {
        *d ^= s;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn xor_slices_avx2(dst: &mut [u8], src: &[u8]) {
    use std::arch::x86_64::*;
    let len = dst.len();
    let d_ptr = dst.as_mut_ptr();
    let s_ptr = src.as_ptr();
    let mut i = 0usize;
    // SAFETY: `i + 64 <= len == src.len()`, unaligned loads/stores on valid slices.
    unsafe {
        while i + 64 <= len {
            let d0 = _mm256_loadu_si256(d_ptr.add(i).cast());
            let s0 = _mm256_loadu_si256(s_ptr.add(i).cast());
            let d1 = _mm256_loadu_si256(d_ptr.add(i + 32).cast());
            let s1 = _mm256_loadu_si256(s_ptr.add(i + 32).cast());
            _mm256_storeu_si256(d_ptr.add(i).cast(), _mm256_xor_si256(d0, s0));
            _mm256_storeu_si256(d_ptr.add(i + 32).cast(), _mm256_xor_si256(d1, s1));
            i += 64;
        }
        if i + 32 <= len {
            let d0 = _mm256_loadu_si256(d_ptr.add(i).cast());
            let s0 = _mm256_loadu_si256(s_ptr.add(i).cast());
            _mm256_storeu_si256(d_ptr.add(i).cast(), _mm256_xor_si256(d0, s0));
            i += 32;
        }
    }
    if i < len {
        xor_slices_scalar(&mut dst[i..], &src[i..]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf_mul_add_avx2(dst: &mut [u8], src: &[u8], lo: &[u8; 16], hi: &[u8; 16], row: &[u8; 256]) {
    use std::arch::x86_64::*;
    let len = dst.len();
    let d_ptr = dst.as_mut_ptr();
    let s_ptr = src.as_ptr();
    let mut i = 0usize;
    // SAFETY: `lo`/`hi` are 16-byte arrays; all slice loads/stores stay within `len`.
    unsafe {
        let lo_128 = _mm_loadu_si128(lo.as_ptr().cast());
        let hi_128 = _mm_loadu_si128(hi.as_ptr().cast());
        let lo_v = _mm256_broadcastsi128_si256(lo_128);
        let hi_v = _mm256_broadcastsi128_si256(hi_128);
        let mask_0f = _mm256_set1_epi8(0x0f);

        while i + 64 <= len {
            let s0 = _mm256_loadu_si256(s_ptr.add(i).cast());
            let s1 = _mm256_loadu_si256(s_ptr.add(i + 32).cast());
            let d0 = _mm256_loadu_si256(d_ptr.add(i).cast());
            let d1 = _mm256_loadu_si256(d_ptr.add(i + 32).cast());

            let lo0 = _mm256_and_si256(s0, mask_0f);
            let hi0 = _mm256_and_si256(_mm256_srli_epi16(s0, 4), mask_0f);
            let p0 = _mm256_xor_si256(_mm256_shuffle_epi8(lo_v, lo0), _mm256_shuffle_epi8(hi_v, hi0));

            let lo1 = _mm256_and_si256(s1, mask_0f);
            let hi1 = _mm256_and_si256(_mm256_srli_epi16(s1, 4), mask_0f);
            let p1 = _mm256_xor_si256(_mm256_shuffle_epi8(lo_v, lo1), _mm256_shuffle_epi8(hi_v, hi1));

            _mm256_storeu_si256(d_ptr.add(i).cast(), _mm256_xor_si256(d0, p0));
            _mm256_storeu_si256(d_ptr.add(i + 32).cast(), _mm256_xor_si256(d1, p1));
            i += 64;
        }
        if i + 32 <= len {
            let s0 = _mm256_loadu_si256(s_ptr.add(i).cast());
            let d0 = _mm256_loadu_si256(d_ptr.add(i).cast());
            let lo0 = _mm256_and_si256(s0, mask_0f);
            let hi0 = _mm256_and_si256(_mm256_srli_epi16(s0, 4), mask_0f);
            let p0 = _mm256_xor_si256(_mm256_shuffle_epi8(lo_v, lo0), _mm256_shuffle_epi8(hi_v, hi0));
            _mm256_storeu_si256(d_ptr.add(i).cast(), _mm256_xor_si256(d0, p0));
            i += 32;
        }
        if i + 16 <= len {
            let mask_128 = _mm_set1_epi8(0x0f);
            let s0 = _mm_loadu_si128(s_ptr.add(i).cast());
            let d0 = _mm_loadu_si128(d_ptr.add(i).cast());
            let lo0 = _mm_and_si128(s0, mask_128);
            let hi0 = _mm_and_si128(_mm_srli_epi16(s0, 4), mask_128);
            let p0 = _mm_xor_si128(_mm_shuffle_epi8(lo_128, lo0), _mm_shuffle_epi8(hi_128, hi0));
            _mm_storeu_si128(d_ptr.add(i).cast(), _mm_xor_si128(d0, p0));
            i += 16;
        }
    }
    for (d, &s) in dst[i..].iter_mut().zip(&src[i..]) {
        *d ^= row[s as usize];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf_mul_write_avx2(dst: &mut [u8], src: &[u8], lo: &[u8; 16], hi: &[u8; 16], row: &[u8; 256]) {
    use std::arch::x86_64::*;
    let len = dst.len();
    let d_ptr = dst.as_mut_ptr();
    let s_ptr = src.as_ptr();
    let mut i = 0usize;
    // SAFETY: `lo`/`hi` are 16-byte arrays; all slice loads/stores stay within `len`.
    unsafe {
        let lo_128 = _mm_loadu_si128(lo.as_ptr().cast());
        let hi_128 = _mm_loadu_si128(hi.as_ptr().cast());
        let lo_v = _mm256_broadcastsi128_si256(lo_128);
        let hi_v = _mm256_broadcastsi128_si256(hi_128);
        let mask_0f = _mm256_set1_epi8(0x0f);

        while i + 64 <= len {
            let s0 = _mm256_loadu_si256(s_ptr.add(i).cast());
            let s1 = _mm256_loadu_si256(s_ptr.add(i + 32).cast());

            let lo0 = _mm256_and_si256(s0, mask_0f);
            let hi0 = _mm256_and_si256(_mm256_srli_epi16(s0, 4), mask_0f);
            let p0 = _mm256_xor_si256(_mm256_shuffle_epi8(lo_v, lo0), _mm256_shuffle_epi8(hi_v, hi0));

            let lo1 = _mm256_and_si256(s1, mask_0f);
            let hi1 = _mm256_and_si256(_mm256_srli_epi16(s1, 4), mask_0f);
            let p1 = _mm256_xor_si256(_mm256_shuffle_epi8(lo_v, lo1), _mm256_shuffle_epi8(hi_v, hi1));

            _mm256_storeu_si256(d_ptr.add(i).cast(), p0);
            _mm256_storeu_si256(d_ptr.add(i + 32).cast(), p1);
            i += 64;
        }
        if i + 32 <= len {
            let s0 = _mm256_loadu_si256(s_ptr.add(i).cast());
            let lo0 = _mm256_and_si256(s0, mask_0f);
            let hi0 = _mm256_and_si256(_mm256_srli_epi16(s0, 4), mask_0f);
            let p0 = _mm256_xor_si256(_mm256_shuffle_epi8(lo_v, lo0), _mm256_shuffle_epi8(hi_v, hi0));
            _mm256_storeu_si256(d_ptr.add(i).cast(), p0);
            i += 32;
        }
        if i + 16 <= len {
            let mask_128 = _mm_set1_epi8(0x0f);
            let s0 = _mm_loadu_si128(s_ptr.add(i).cast());
            let lo0 = _mm_and_si128(s0, mask_128);
            let hi0 = _mm_and_si128(_mm_srli_epi16(s0, 4), mask_128);
            let p0 = _mm_xor_si128(_mm_shuffle_epi8(lo_128, lo0), _mm_shuffle_epi8(hi_128, hi0));
            _mm_storeu_si128(d_ptr.add(i).cast(), p0);
            i += 16;
        }
    }
    for (d, &s) in dst[i..].iter_mut().zip(&src[i..]) {
        *d = row[s as usize];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gf_mul_scale_avx2(buf: &mut [u8], lo: &[u8; 16], hi: &[u8; 16], row: &[u8; 256]) {
    use std::arch::x86_64::*;
    let len = buf.len();
    let ptr = buf.as_mut_ptr();
    let mut i = 0usize;
    // SAFETY: `lo`/`hi` are 16-byte arrays; all slice loads/stores stay within `len`.
    unsafe {
        let lo_128 = _mm_loadu_si128(lo.as_ptr().cast());
        let hi_128 = _mm_loadu_si128(hi.as_ptr().cast());
        let lo_v = _mm256_broadcastsi128_si256(lo_128);
        let hi_v = _mm256_broadcastsi128_si256(hi_128);
        let mask_0f = _mm256_set1_epi8(0x0f);

        while i + 32 <= len {
            let s0 = _mm256_loadu_si256(ptr.add(i).cast());
            let lo0 = _mm256_and_si256(s0, mask_0f);
            let hi0 = _mm256_and_si256(_mm256_srli_epi16(s0, 4), mask_0f);
            let p0 = _mm256_xor_si256(_mm256_shuffle_epi8(lo_v, lo0), _mm256_shuffle_epi8(hi_v, hi0));
            _mm256_storeu_si256(ptr.add(i).cast(), p0);
            i += 32;
        }
        if i + 16 <= len {
            let mask_128 = _mm_set1_epi8(0x0f);
            let s0 = _mm_loadu_si128(ptr.add(i).cast());
            let lo0 = _mm_and_si128(s0, mask_128);
            let hi0 = _mm_and_si128(_mm_srli_epi16(s0, 4), mask_128);
            let p0 = _mm_xor_si128(_mm_shuffle_epi8(lo_128, lo0), _mm_shuffle_epi8(hi_128, hi0));
            _mm_storeu_si128(ptr.add(i).cast(), p0);
            i += 16;
        }
    }
    for d in &mut buf[i..] {
        *d = row[*d as usize];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn gf_mul_add_ssse3(dst: &mut [u8], src: &[u8], lo: &[u8; 16], hi: &[u8; 16], row: &[u8; 256]) {
    use std::arch::x86_64::*;
    let len = dst.len();
    let d_ptr = dst.as_mut_ptr();
    let s_ptr = src.as_ptr();
    let mut i = 0usize;
    // SAFETY: `lo`/`hi` are 16-byte arrays; all slice loads/stores stay within `len`.
    unsafe {
        let lo_128 = _mm_loadu_si128(lo.as_ptr().cast());
        let hi_128 = _mm_loadu_si128(hi.as_ptr().cast());
        let mask_0f = _mm_set1_epi8(0x0f);
        while i + 16 <= len {
            let s0 = _mm_loadu_si128(s_ptr.add(i).cast());
            let d0 = _mm_loadu_si128(d_ptr.add(i).cast());
            let lo0 = _mm_and_si128(s0, mask_0f);
            let hi0 = _mm_and_si128(_mm_srli_epi16(s0, 4), mask_0f);
            let p0 = _mm_xor_si128(_mm_shuffle_epi8(lo_128, lo0), _mm_shuffle_epi8(hi_128, hi0));
            _mm_storeu_si128(d_ptr.add(i).cast(), _mm_xor_si128(d0, p0));
            i += 16;
        }
    }
    for (d, &s) in dst[i..].iter_mut().zip(&src[i..]) {
        *d ^= row[s as usize];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn gf_mul_write_ssse3(dst: &mut [u8], src: &[u8], lo: &[u8; 16], hi: &[u8; 16], row: &[u8; 256]) {
    use std::arch::x86_64::*;
    let len = dst.len();
    let d_ptr = dst.as_mut_ptr();
    let s_ptr = src.as_ptr();
    let mut i = 0usize;
    // SAFETY: `lo`/`hi` are 16-byte arrays; all slice loads/stores stay within `len`.
    unsafe {
        let lo_128 = _mm_loadu_si128(lo.as_ptr().cast());
        let hi_128 = _mm_loadu_si128(hi.as_ptr().cast());
        let mask_0f = _mm_set1_epi8(0x0f);
        while i + 16 <= len {
            let s0 = _mm_loadu_si128(s_ptr.add(i).cast());
            let lo0 = _mm_and_si128(s0, mask_0f);
            let hi0 = _mm_and_si128(_mm_srli_epi16(s0, 4), mask_0f);
            let p0 = _mm_xor_si128(_mm_shuffle_epi8(lo_128, lo0), _mm_shuffle_epi8(hi_128, hi0));
            _mm_storeu_si128(d_ptr.add(i).cast(), p0);
            i += 16;
        }
    }
    for (d, &s) in dst[i..].iter_mut().zip(&src[i..]) {
        *d = row[s as usize];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn gf_mul_scale_ssse3(buf: &mut [u8], lo: &[u8; 16], hi: &[u8; 16], row: &[u8; 256]) {
    use std::arch::x86_64::*;
    let len = buf.len();
    let ptr = buf.as_mut_ptr();
    let mut i = 0usize;
    // SAFETY: `lo`/`hi` are 16-byte arrays; all slice loads/stores stay within `len`.
    unsafe {
        let lo_128 = _mm_loadu_si128(lo.as_ptr().cast());
        let hi_128 = _mm_loadu_si128(hi.as_ptr().cast());
        let mask_0f = _mm_set1_epi8(0x0f);
        while i + 16 <= len {
            let s0 = _mm_loadu_si128(ptr.add(i).cast());
            let lo0 = _mm_and_si128(s0, mask_0f);
            let hi0 = _mm_and_si128(_mm_srli_epi16(s0, 4), mask_0f);
            let p0 = _mm_xor_si128(_mm_shuffle_epi8(lo_128, lo0), _mm_shuffle_epi8(hi_128, hi0));
            _mm_storeu_si128(ptr.add(i).cast(), p0);
            i += 16;
        }
    }
    for d in &mut buf[i..] {
        *d = row[*d as usize];
    }
}

/// Computes `dst[i] ^= coeff * src[i]` over GF(2^8).
#[inline]
fn gf_mul_add_slice(t: &GfTables, dst: &mut [u8], src: &[u8], coeff: u8) {
    assert_eq!(dst.len(), src.len());
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        #[cfg(target_arch = "x86_64")]
        if t.simd_mode == 2 {
            // SAFETY: `simd_mode == 2` verified AVX2 support at init.
            unsafe { xor_slices_avx2(dst, src) };
            return;
        }
        xor_slices_scalar(dst, src);
        return;
    }
    let c = coeff as usize;
    let row = &t.mul[c];
    #[cfg(target_arch = "x86_64")]
    {
        if t.simd_mode == 2 {
            // SAFETY: `simd_mode == 2` verified AVX2 support at init.
            unsafe { gf_mul_add_avx2(dst, src, &t.mul_lo[c], &t.mul_hi[c], row) };
            return;
        }
        if t.simd_mode == 1 {
            // SAFETY: `simd_mode == 1` verified SSSE3 support at init.
            unsafe { gf_mul_add_ssse3(dst, src, &t.mul_lo[c], &t.mul_hi[c], row) };
            return;
        }
    }
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d ^= row[s as usize];
    }
}

/// Computes `dst[i] = coeff * src[i]` over GF(2^8) without requiring `dst` to be zeroed first.
#[inline]
fn gf_mul_write_slice(t: &GfTables, dst: &mut [u8], src: &[u8], coeff: u8) {
    assert_eq!(dst.len(), src.len());
    if coeff == 0 {
        dst.fill(0);
        return;
    }
    if coeff == 1 {
        dst.copy_from_slice(src);
        return;
    }
    let c = coeff as usize;
    let row = &t.mul[c];
    #[cfg(target_arch = "x86_64")]
    {
        if t.simd_mode == 2 {
            // SAFETY: `simd_mode == 2` verified AVX2 support at init.
            unsafe { gf_mul_write_avx2(dst, src, &t.mul_lo[c], &t.mul_hi[c], row) };
            return;
        }
        if t.simd_mode == 1 {
            // SAFETY: `simd_mode == 1` verified SSSE3 support at init.
            unsafe { gf_mul_write_ssse3(dst, src, &t.mul_lo[c], &t.mul_hi[c], row) };
            return;
        }
    }
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = row[s as usize];
    }
}

/// Computes `buf[i] = coeff * buf[i]` in-place over GF(2^8).
#[inline]
fn gf_mul_scale_in_place(t: &GfTables, buf: &mut [u8], coeff: u8) {
    if coeff == 1 {
        return;
    }
    if coeff == 0 {
        buf.fill(0);
        return;
    }
    let c = coeff as usize;
    let row = &t.mul[c];
    #[cfg(target_arch = "x86_64")]
    {
        if t.simd_mode == 2 {
            // SAFETY: `simd_mode == 2` verified AVX2 support at init.
            unsafe { gf_mul_scale_avx2(buf, &t.mul_lo[c], &t.mul_hi[c], row) };
            return;
        }
        if t.simd_mode == 1 {
            // SAFETY: `simd_mode == 1` verified SSSE3 support at init.
            unsafe { gf_mul_scale_ssse3(buf, &t.mul_lo[c], &t.mul_hi[c], row) };
            return;
        }
    }
    for d in buf {
        *d = row[*d as usize];
    }
}

/// Cauchy parity coefficient `C[parity_idx][src_idx]` for a block with `k` source symbols.
#[inline]
fn cauchy_coeff(t: &GfTables, k: usize, parity_idx: usize, src_idx: usize) -> u8 {
    let x = (k + parity_idx) as u8;
    let y = src_idx as u8;
    gf_inv(t, x ^ y)
}

/// Generates parity symbol `parity_idx` (`0..MAX_PARITY_SYMBOLS`) from all `k`
/// equal-length source symbols.
pub fn encode_parity_symbol(sources: &[&[u8]], parity_idx: usize, out: &mut [u8]) -> Result<()> {
    let k = sources.len();
    ensure!((1..=MAX_SOURCE_SYMBOLS).contains(&k), "invalid RS source count k={k}");
    ensure!(parity_idx < MAX_PARITY_SYMBOLS, "invalid parity index {parity_idx}");
    let sym_len = out.len();
    ensure!(sym_len > 0, "symbol length must be non-zero");
    for s in sources {
        ensure!(s.len() == sym_len, "source symbol length mismatch");
    }

    let t = gf_tables();
    let coeff0 = cauchy_coeff(t, k, parity_idx, 0);
    gf_mul_write_slice(t, out, sources[0], coeff0);
    for (j, src) in sources.iter().enumerate().skip(1) {
        let coeff = cauchy_coeff(t, k, parity_idx, j);
        gf_mul_add_slice(t, out, src, coeff);
    }
    Ok(())
}

/// Generates `m` parity symbols (`0..m`) for `k` equal-length source symbols.
pub fn encode_parity_block(sources: &[&[u8]], m: usize, sym_len: usize) -> Result<Vec<Vec<u8>>> {
    ensure!(m <= MAX_PARITY_SYMBOLS, "invalid RS parity count m={m}");
    if m == 0 {
        return Ok(Vec::new());
    }
    let mut parities = Vec::with_capacity(m);
    for p in 0..m {
        let mut buf = vec![0u8; sym_len];
        encode_parity_symbol(sources, p, &mut buf)?;
        parities.push(buf);
    }
    Ok(parities)
}

/// Recovers all missing source symbols from borrowed present source & parity slices,
/// avoiding copies of already-received source payloads.
///
/// Returns `(source_idx, recovered_bytes)` for each missing source symbol (`empty`
/// if all `k` source symbols are already present — zero arithmetic performed).
pub fn recover_missing_from_slices(
    sources: &[Option<&[u8]>],
    parities: &[(usize, &[u8])],
    sym_len: usize,
) -> Result<Vec<(usize, Vec<u8>)>> {
    let k = sources.len();
    ensure!((1..=MAX_SOURCE_SYMBOLS).contains(&k), "invalid RS source count k={k}");
    ensure!(sym_len > 0, "symbol length must be non-zero");

    let mut missing_cols = [0usize; MAX_SOURCE_SYMBOLS];
    let mut missing_len = 0usize;
    let mut present_cols = [0usize; MAX_SOURCE_SYMBOLS];
    let mut present_len = 0usize;
    for (j, slot) in sources.iter().enumerate() {
        match slot {
            Some(buf) => {
                ensure!(buf.len() == sym_len, "present source {j} length mismatch");
                present_cols[present_len] = j;
                present_len += 1;
            }
            None => {
                missing_cols[missing_len] = j;
                missing_len += 1;
            }
        }
    }

    let r = missing_len;
    if r == 0 {
        return Ok(Vec::new());
    }
    ensure!(
        parities.len() >= r,
        "need {r} parity symbols to recover block, only have {}",
        parities.len()
    );

    let t = gf_tables();
    let chosen = &parities[..r];
    for &(p_idx, p_buf) in chosen {
        ensure!(p_idx < MAX_PARITY_SYMBOLS, "invalid parity index {p_idx}");
        ensure!(p_buf.len() == sym_len, "parity {p_idx} length mismatch");
    }

    // Fast path for single missing source symbol (most common WAN recovery case):
    // single allocation + in-place GF scale, zero matrix allocation or extra copy.
    if r == 1 {
        let (p_idx, p_buf) = chosen[0];
        let missing_idx = missing_cols[0];
        let mut out = p_buf.to_vec();
        for &j in &present_cols[..present_len] {
            let coeff = cauchy_coeff(t, k, p_idx, j);
            gf_mul_add_slice(t, &mut out, sources[j].unwrap(), coeff);
        }
        let inv_coeff = gf_inv(t, cauchy_coeff(t, k, p_idx, missing_idx));
        gf_mul_scale_in_place(t, &mut out, inv_coeff);
        return Ok(vec![(missing_idx, out)]);
    }

    // 1. Build RHS vectors: `rhs[row] = parity[p_idx] ^ sum_{j present} C[p_idx][j] * src[j]`.
    let mut rhs: Vec<Vec<u8>> = Vec::with_capacity(r);
    for &(p_idx, p_buf) in chosen {
        let mut row_vec = p_buf.to_vec();
        for &j in &present_cols[..present_len] {
            let coeff = cauchy_coeff(t, k, p_idx, j);
            gf_mul_add_slice(t, &mut row_vec, sources[j].unwrap(), coeff);
        }
        rhs.push(row_vec);
    }

    // 2. Invert the r x r Cauchy submatrix `A[row][col] = C[chosen[row]][missing_cols[col]]`
    //    via Gauss-Jordan elimination over GF(2^8) on stack storage (zero heap allocs).
    let mut mat = [[0u8; MAX_PARITY_SYMBOLS]; MAX_PARITY_SYMBOLS];
    let mut inv = [[0u8; MAX_PARITY_SYMBOLS]; MAX_PARITY_SYMBOLS];
    for row in 0..r {
        let p_idx = chosen[row].0;
        inv[row][row] = 1;
        for col in 0..r {
            mat[row][col] = cauchy_coeff(t, k, p_idx, missing_cols[col]);
        }
    }

    for pivot in 0..r {
        let swap_row = (pivot..r)
            .find(|&row| mat[row][pivot] != 0)
            .ok_or_else(|| anyhow::anyhow!("singular RS matrix (duplicate parity index?)"))?;
        if swap_row != pivot {
            mat.swap(pivot, swap_row);
            inv.swap(pivot, swap_row);
        }
        let scale = gf_inv(t, mat[pivot][pivot]);
        if scale != 1 {
            for cell in &mut mat[pivot][pivot..r] {
                *cell = gf_mul(t, *cell, scale);
            }
            for cell in &mut inv[pivot][..r] {
                *cell = gf_mul(t, *cell, scale);
            }
        }
        for row in 0..r {
            if row == pivot {
                continue;
            }
            let factor = mat[row][pivot];
            if factor != 0 {
                for col in pivot..r {
                    let sub = gf_mul(t, factor, mat[pivot][col]);
                    mat[row][col] ^= sub;
                }
                for col in 0..r {
                    let sub = gf_mul(t, factor, inv[pivot][col]);
                    inv[row][col] ^= sub;
                }
            }
        }
    }

    // 3. Reconstruct each missing source symbol: `src[missing[c]] = sum_row inv[c][row] * rhs[row]`.
    let mut recovered = Vec::with_capacity(r);
    for c in 0..r {
        let mut out = vec![0u8; sym_len];
        gf_mul_write_slice(t, &mut out, &rhs[0], inv[c][0]);
        for (row, rhs_row) in rhs.iter().enumerate().skip(1) {
            let coeff = inv[c][row];
            gf_mul_add_slice(t, &mut out, rhs_row, coeff);
        }
        recovered.push((missing_cols[c], out));
    }

    Ok(recovered)
}

/// Recovers all missing source symbols in-place given at least `k` total symbols
/// across `sources` (length `k`, missing slots are `None`) and `parities`
/// (`(parity_idx, payload)` where `parity_idx = symbol_id - k`).
///
/// Returns the indices of source symbols that were recovered (`empty` if all
/// `k` source symbols were already present — zero arithmetic performed).
pub fn recover_missing_sources(
    sources: &mut [Option<Vec<u8>>],
    parities: &[(usize, &[u8])],
    sym_len: usize,
) -> Result<Vec<usize>> {
    let k = sources.len();
    ensure!((1..=MAX_SOURCE_SYMBOLS).contains(&k), "invalid RS source count k={k}");
    let mut borrowed = [None; MAX_SOURCE_SYMBOLS];
    for (j, slot) in sources.iter().enumerate() {
        borrowed[j] = slot.as_deref();
    }
    let recovered = recover_missing_from_slices(&borrowed[..k], parities, sym_len)?;
    let mut indices = Vec::with_capacity(recovered.len());
    for (idx, bytes) in recovered {
        sources[idx] = Some(bytes);
        indices.push(idx);
    }
    Ok(indices)
}

/// Computes the exact probability that an `RS(k + m, k)` block loses strictly
/// more than `m` symbols on a single hop with steady-state loss `loss_rate`
/// and average consecutive loss burst length `avg_burst` (`<= 1.05` = independent
/// Bernoulli, `> 1.05` = 2-state Gilbert-Elliott Markov model) when consecutive
/// symbols of this block are spaced by `interleave_depth` (`>= 1`).
pub fn block_fail_probability(k: usize, m: usize, loss_rate: f64, avg_burst: f64, interleave_depth: usize) -> f64 {
    let n = k + m;
    if n == 0 || loss_rate <= 0.0 {
        return 0.0;
    }
    let p = loss_rate.clamp(0.0, 0.999);
    let m_capped = m.min(MAX_PARITY_SYMBOLS);
    let states = m_capped + 2; // 0..=m_capped exact losses, m_capped+1 absorbs ">m"

    if avg_burst <= 1.05 {
        // Exact binomial tail P(X > m) via zero-allocation stack recurrence.
        let mut dp = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
        let mut next = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
        dp[0] = 1.0;
        let q = 1.0 - p;
        for _ in 0..n {
            next[..states].fill(0.0);
            next[m_capped + 1] = dp[m_capped + 1];
            for i in 0..=m_capped {
                let v = dp[i];
                if v != 0.0 {
                    next[i] += v * q;
                    next[i + 1] += v * p;
                }
            }
            dp[..states].copy_from_slice(&next[..states]);
        }
        return dp[m_capped + 1];
    }

    // 2-state Gilbert-Elliott Markov chain:
    //   P(B -> G) = r = 1 / L
    //   P(G -> B) = g2b = p * r / (1 - p)
    // Raised to power `d = interleave_depth` for d-way interleaved symbol spacing.
    let r = (1.0 / avg_burst.max(1.05)).clamp(0.01, 1.0);
    let g2b = (p * r / (1.0 - p)).clamp(0.0, 1.0);
    let mut t_gg = 1.0 - g2b;
    let mut t_gb = g2b;
    let mut t_bg = r;
    let mut t_bb = 1.0 - r;

    let d = interleave_depth.max(1);
    if d > 1 {
        // Matrix power P^d for 2x2 transition matrix.
        let (b_gg, b_gb, b_bg, b_bb) = (t_gg, t_gb, t_bg, t_bb);
        for _ in 1..d {
            let n_gg = t_gg * b_gg + t_gb * b_bg;
            let n_gb = t_gg * b_gb + t_gb * b_bb;
            let n_bg = t_bg * b_gg + t_bb * b_bg;
            let n_bb = t_bg * b_gb + t_bb * b_bb;
            t_gg = n_gg;
            t_gb = n_gb;
            t_bg = n_bg;
            t_bb = n_bb;
        }
    }

    // Stack-allocated DP state: (prob_good[losses], prob_bad[losses]), bucket m+1 absorbs ">m".
    let mut g = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
    let mut b = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
    let mut ng = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
    let mut nb = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
    // Stationary initial distribution on the first symbol of the block.
    g[0] = 1.0 - p;
    b[1.min(m_capped + 1)] = p;

    for _ in 1..n {
        ng[..states].fill(0.0);
        nb[..states].fill(0.0);
        for i in 0..states {
            let gi = g[i];
            let bi = b[i];
            if gi != 0.0 || bi != 0.0 {
                // Transition into Good (0 new loss):
                ng[i] += gi * t_gg + bi * t_bg;
                // Transition into Bad (+1 loss):
                let j = (i + 1).min(m_capped + 1);
                nb[j] += gi * t_gb + bi * t_bb;
            }
        }
        g[..states].copy_from_slice(&ng[..states]);
        b[..states].copy_from_slice(&nb[..states]);
    }
    (g[m_capped + 1] + b[m_capped + 1]).clamp(0.0, 1.0)
}

/// Adaptive parity count parameters for one QUIC hop.
#[derive(Clone, Copy, Debug)]
pub struct AdaptiveFecInput {
    /// Number of source symbols in this block (`1..=32`).
    pub k: usize,
    /// Total blocks in this frame (`>= 1`).
    pub total_blocks: usize,
    /// Intra-frame interleaving depth across concurrent blocks (`1..=4`).
    pub interleave_depth: usize,
    /// Measured raw packet loss rate on this hop in `[0.0, 1.0)`.
    pub loss_rate: f64,
    /// Measured average consecutive lost packet run length (`>= 1.0`).
    pub avg_burst: f64,
    /// True for keyframe / random-access point (higher protection priority).
    pub is_keyframe: bool,
    /// True when the hop is experiencing shallow-buffer queueing congestion
    /// rather than random wireless/WAN loss — restricts parity so FEC never
    /// amplifies router tail-drop queues.
    pub queueing_congested: bool,
}

/// Computes the optimal parity symbol count `m` (`0..=MAX_PARITY_SYMBOLS`) for
/// a single block on one hop, balancing first-pass recovery target against
/// bandwidth overhead and shallow-buffer safety.
///
/// Advances a single stack-allocated binomial or Gilbert-Elliott DP one symbol
/// at a time across `n = k + 1 ..= k + max_m`, yielding the exact same result as
/// evaluating `block_fail_probability(k, m, ...)` for each `m` in ~10x less CPU.
pub fn compute_adaptive_parity(input: AdaptiveFecInput) -> usize {
    let k = input.k.clamp(1, MAX_SOURCE_SYMBOLS);
    if input.loss_rate < 0.001 {
        return 0;
    }
    if input.queueing_congested {
        // Under shallow-buffer tail-drop (e.g. S6), extra FEC parity worsens
        // queue overflow. Allow at most 1 light parity symbol on keyframes only
        // when non-trivial loss exists; keep P-frames at m=0.
        return if input.is_keyframe && input.loss_rate >= 0.02 && k >= 4 {
            1
        } else {
            0
        };
    }

    let blocks = input.total_blocks.max(1) as f64;
    // Keyframes target 99.9% first-pass recovery; P-frames target ~98.8% first-pass
    // recovery while instant tx_seq-gap NACK catches the rare residual in 1 RTT.
    let eps_frame = if input.is_keyframe { 0.001 } else { 0.012 };
    let eps_block = (eps_frame / (2.0 * blocks)).clamp(1e-5, 0.05);

    // Overhead cap scales with frame importance and burst severity while
    // guaranteeing small blocks still get integral symbol protection.
    let max_ratio = if input.is_keyframe {
        0.45
    } else if input.avg_burst >= 1.6 {
        0.32
    } else {
        0.26
    };
    let min_cap = if input.is_keyframe { 2 } else { 1 };
    let max_m = (((k as f64) * max_ratio).ceil() as usize)
        .max(min_cap)
        .min(MAX_PARITY_SYMBOLS);

    // Apply a mild 1.10x safety margin on estimated loss to absorb short-term variance.
    let p = (input.loss_rate * 1.10).clamp(0.0, 0.35);
    let states = max_m + 2; // 0..=max_m exact losses, max_m+1 absorbs ">max_m"

    if input.avg_burst <= 1.05 {
        let mut dp = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
        let mut next = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
        dp[0] = 1.0;
        let q = 1.0 - p;
        let step_binom = |dp: &mut [f64], next: &mut [f64]| {
            next[..states].fill(0.0);
            next[max_m + 1] = dp[max_m + 1];
            for i in 0..=max_m {
                let v = dp[i];
                if v != 0.0 {
                    next[i] += v * q;
                    next[i + 1] += v * p;
                }
            }
            dp[..states].copy_from_slice(&next[..states]);
        };
        for _ in 0..k {
            step_binom(&mut dp, &mut next);
        }
        for m in 1..=max_m {
            step_binom(&mut dp, &mut next);
            let fail_prob: f64 = dp[(m + 1)..states].iter().sum();
            if fail_prob <= eps_block {
                return m;
            }
        }
        return max_m;
    }

    let r = (1.0 / input.avg_burst.max(1.05)).clamp(0.01, 1.0);
    let g2b = (p * r / (1.0 - p)).clamp(0.0, 1.0);
    let mut t_gg = 1.0 - g2b;
    let mut t_gb = g2b;
    let mut t_bg = r;
    let mut t_bb = 1.0 - r;

    let d = input.interleave_depth.max(1);
    if d > 1 {
        let (b_gg, b_gb, b_bg, b_bb) = (t_gg, t_gb, t_bg, t_bb);
        for _ in 1..d {
            let n_gg = t_gg * b_gg + t_gb * b_bg;
            let n_gb = t_gg * b_gb + t_gb * b_bb;
            let n_bg = t_bg * b_gg + t_bb * b_bg;
            let n_bb = t_bg * b_gb + t_bb * b_bb;
            t_gg = n_gg;
            t_gb = n_gb;
            t_bg = n_bg;
            t_bb = n_bb;
        }
    }

    let mut g = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
    let mut b = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
    let mut ng = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
    let mut nb = [0.0_f64; MAX_PARITY_SYMBOLS + 2];
    g[0] = 1.0 - p;
    b[1.min(max_m + 1)] = p;

    let step_ge = |g: &mut [f64], b: &mut [f64], ng: &mut [f64], nb: &mut [f64]| {
        ng[..states].fill(0.0);
        nb[..states].fill(0.0);
        for i in 0..states {
            let gi = g[i];
            let bi = b[i];
            if gi != 0.0 || bi != 0.0 {
                ng[i] += gi * t_gg + bi * t_bg;
                let j = (i + 1).min(max_m + 1);
                nb[j] += gi * t_gb + bi * t_bb;
            }
        }
        g[..states].copy_from_slice(&ng[..states]);
        b[..states].copy_from_slice(&nb[..states]);
    };

    for _ in 1..k {
        step_ge(&mut g, &mut b, &mut ng, &mut nb);
    }
    for m in 1..=max_m {
        step_ge(&mut g, &mut b, &mut ng, &mut nb);
        let mut fail_prob = 0.0;
        for i in (m + 1)..states {
            fail_prob += g[i] + b[i];
        }
        if fail_prob.clamp(0.0, 1.0) <= eps_block {
            return m;
        }
    }
    max_m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cauchy_rs_recovers_any_erasure_pattern_up_to_m() {
        let k = 16;
        let m = 6;
        let sym_len = 1100;
        let originals: Vec<Vec<u8>> = (0..k)
            .map(|j| {
                (0..sym_len)
                    .map(|i| ((j * 37 + i * 13 + (i >> 3)) & 0xff) as u8)
                    .collect()
            })
            .collect();
        let refs: Vec<&[u8]> = originals.iter().map(Vec::as_slice).collect();
        let parities = encode_parity_block(&refs, m, sym_len).unwrap();
        assert_eq!(parities.len(), m);

        // Pattern 1: lose first 6 source symbols, recover with all 6 parities.
        let mut rx: Vec<Option<Vec<u8>>> = originals.iter().cloned().map(Some).collect();
        for slot in &mut rx[0..6] {
            *slot = None;
        }
        let p_refs: Vec<(usize, &[u8])> = parities.iter().enumerate().map(|(i, p)| (i, p.as_slice())).collect();
        let recovered = recover_missing_sources(&mut rx, &p_refs, sym_len).unwrap();
        assert_eq!(recovered, vec![0, 1, 2, 3, 4, 5]);
        for j in 0..k {
            assert_eq!(rx[j].as_ref().unwrap(), &originals[j]);
        }

        // Pattern 2: lose scattered source symbols and only use odd/high parity indices.
        let mut rx2: Vec<Option<Vec<u8>>> = originals.iter().cloned().map(Some).collect();
        let missing = [1, 5, 11, 15];
        for &idx in &missing {
            rx2[idx] = None;
        }
        let subset_parities = vec![
            (5, parities[5].as_slice()),
            (2, parities[2].as_slice()),
            (0, parities[0].as_slice()),
            (4, parities[4].as_slice()),
        ];
        let recovered2 = recover_missing_sources(&mut rx2, &subset_parities, sym_len).unwrap();
        assert_eq!(recovered2, missing);
        for j in 0..k {
            assert_eq!(rx2[j].as_ref().unwrap(), &originals[j]);
        }

        // Pattern 3: complete sources perform zero work.
        let mut rx3: Vec<Option<Vec<u8>>> = originals.iter().cloned().map(Some).collect();
        assert!(recover_missing_sources(&mut rx3, &[], sym_len).unwrap().is_empty());
    }

    #[test]
    fn max_block_k32_m12_recovers_full_12_symbol_burst() {
        let k = 32;
        let m = 12;
        let sym_len = 256;
        let originals: Vec<Vec<u8>> = (0..k)
            .map(|j| (0..sym_len).map(|i| (((j * 71) ^ (i * 19)) & 0xff) as u8).collect())
            .collect();
        let refs: Vec<&[u8]> = originals.iter().map(Vec::as_slice).collect();
        let parities = encode_parity_block(&refs, m, sym_len).unwrap();

        let mut rx: Vec<Option<Vec<u8>>> = originals.iter().cloned().map(Some).collect();
        for slot in &mut rx[10..22] {
            *slot = None;
        }
        let p_refs: Vec<(usize, &[u8])> = parities.iter().enumerate().map(|(i, p)| (i, p.as_slice())).collect();
        let recovered = recover_missing_sources(&mut rx, &p_refs, sym_len).unwrap();
        assert_eq!(recovered.len(), 12);
        for j in 0..k {
            assert_eq!(rx[j].as_ref().unwrap(), &originals[j]);
        }
    }

    #[test]
    fn binomial_and_gilbert_elliott_probabilities_match_analytical_values() {
        // k=32, 3% independent loss, m=5 -> ~0.0761%.
        let p_ind = block_fail_probability(32, 5, 0.03, 1.0, 1);
        assert!(
            (p_ind - 0.000761).abs() < 0.0001,
            "unexpected binomial fail prob: {p_ind}"
        );

        // k=32, 5% GE burst (L=2.5), m=8 without interleaving -> ~3.09%.
        let p_ge1 = block_fail_probability(32, 8, 0.05, 2.5, 1);
        assert!((p_ge1 - 0.0309).abs() < 0.004, "unexpected GE d=1 fail prob: {p_ge1}");

        // Same 5% GE burst with 4-block interleaving drops failure rate by >25x (~0.087%).
        let p_ge4 = block_fail_probability(32, 8, 0.05, 2.5, 4);
        assert!(
            p_ge4 < 0.0015 && p_ge1 / p_ge4 > 20.0,
            "expected >20x gain from 4-block interleaving, got d=1:{p_ge1} d=4:{p_ge4}"
        );
    }

    #[test]
    fn adaptive_parity_disables_on_clean_or_congested_and_scales_with_loss_and_burst() {
        // Clean link -> m = 0.
        assert_eq!(
            compute_adaptive_parity(AdaptiveFecInput {
                k: 32,
                total_blocks: 2,
                interleave_depth: 2,
                loss_rate: 0.0,
                avg_burst: 1.0,
                is_keyframe: false,
                queueing_congested: false,
            }),
            0
        );
        // Shallow-buffer congestion (S6) -> P-frames strictly m = 0.
        assert_eq!(
            compute_adaptive_parity(AdaptiveFecInput {
                k: 16,
                total_blocks: 1,
                interleave_depth: 1,
                loss_rate: 0.04,
                avg_burst: 2.0,
                is_keyframe: false,
                queueing_congested: true,
            }),
            0
        );
        // 3% independent loss (S3) -> modest parity (4-6 symbols on k=32).
        let m_s3 = compute_adaptive_parity(AdaptiveFecInput {
            k: 32,
            total_blocks: 2,
            interleave_depth: 2,
            loss_rate: 0.03,
            avg_burst: 1.0,
            is_keyframe: false,
            queueing_congested: false,
        });
        assert!((4..=7).contains(&m_s3), "expected S3 m in 4..=7, got {m_s3}");

        // 5% GE burst with 4-block interleaving stays much tighter than un-interleaved.
        let m_ge_d1 = compute_adaptive_parity(AdaptiveFecInput {
            k: 32,
            total_blocks: 4,
            interleave_depth: 1,
            loss_rate: 0.05,
            avg_burst: 2.5,
            is_keyframe: true,
            queueing_congested: false,
        });
        let m_ge_d4 = compute_adaptive_parity(AdaptiveFecInput {
            k: 32,
            total_blocks: 4,
            interleave_depth: 4,
            loss_rate: 0.05,
            avg_burst: 2.5,
            is_keyframe: true,
            queueing_congested: false,
        });
        assert!(
            m_ge_d4 < m_ge_d1,
            "4-block interleaving should require fewer parity symbols: d4={m_ge_d4} vs d1={m_ge_d1}"
        );
    }

    #[test]
    fn simd_gf_kernels_match_scalar_reference_all_coeffs_and_lengths() {
        let t = gf_tables();
        for &len in &[1usize, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 1112] {
            let src: Vec<u8> = (0..len).map(|i| ((i * 29 + 7) & 0xff) as u8).collect();
            let base: Vec<u8> = (0..len).map(|i| ((i * 53 + 11) & 0xff) as u8).collect();
            for coeff in 0..=255u8 {
                let mut add_got = base.clone();
                gf_mul_add_slice(t, &mut add_got, &src, coeff);
                let mut write_got = vec![0xAAu8; len];
                gf_mul_write_slice(t, &mut write_got, &src, coeff);
                let mut scale_got = src.clone();
                gf_mul_scale_in_place(t, &mut scale_got, coeff);

                for i in 0..len {
                    let prod = gf_mul(t, coeff, src[i]);
                    assert_eq!(write_got[i], prod, "write mismatch len={len} coeff={coeff} i={i}");
                    assert_eq!(scale_got[i], prod, "scale mismatch len={len} coeff={coeff} i={i}");
                    assert_eq!(add_got[i], base[i] ^ prod, "add mismatch len={len} coeff={coeff} i={i}");
                }
            }
        }
    }

    #[test]
    fn single_erasure_fast_path_recovers_exact_symbol() {
        let k = 12;
        let m = 3;
        let sym_len = 1112;
        let originals: Vec<Vec<u8>> = (0..k)
            .map(|j| (0..sym_len).map(|i| ((j * 41 + i * 17) & 0xff) as u8).collect())
            .collect();
        let refs: Vec<&[u8]> = originals.iter().map(Vec::as_slice).collect();
        let parities = encode_parity_block(&refs, m, sym_len).unwrap();

        for missing in 0..k {
            let mut borrowed: Vec<Option<&[u8]>> = originals.iter().map(|v| Some(v.as_slice())).collect();
            borrowed[missing] = None;
            let p_idx = missing % m;
            let rec = recover_missing_from_slices(&borrowed, &[(p_idx, parities[p_idx].as_slice())], sym_len).unwrap();
            assert_eq!(rec.len(), 1);
            assert_eq!(rec[0].0, missing);
            assert_eq!(rec[0].1, originals[missing]);
        }
    }

    #[test]
    fn single_pass_adaptive_parity_matches_reference_block_fail_loop() {
        for &k in &[1usize, 8, 16, 24, 32] {
            for &total_blocks in &[1usize, 2, 4] {
                for &loss_rate in &[0.005, 0.01, 0.03, 0.05] {
                    for &avg_burst in &[1.0, 2.5] {
                        for &is_keyframe in &[false, true] {
                            let input = AdaptiveFecInput {
                                k,
                                total_blocks,
                                interleave_depth: total_blocks.min(4),
                                loss_rate,
                                avg_burst,
                                is_keyframe,
                                queueing_congested: false,
                            };
                            let got = compute_adaptive_parity(input);
                            // Reference brute-force loop over `block_fail_probability`.
                            let eps_frame = if is_keyframe { 0.001 } else { 0.012 };
                            let eps_block = (eps_frame / (2.0 * total_blocks as f64)).clamp(1e-5, 0.05);
                            let max_ratio = if is_keyframe {
                                0.45
                            } else if avg_burst >= 1.6 {
                                0.32
                            } else {
                                0.26
                            };
                            let min_cap = if is_keyframe { 2 } else { 1 };
                            let max_m = (((k as f64) * max_ratio).ceil() as usize)
                                .max(min_cap)
                                .min(MAX_PARITY_SYMBOLS);
                            let p_eff = (loss_rate * 1.10).clamp(0.0, 0.35);
                            let mut expected = max_m;
                            for m in 1..=max_m {
                                if block_fail_probability(k, m, p_eff, avg_burst, total_blocks.min(4)) <= eps_block {
                                    expected = m;
                                    break;
                                }
                            }
                            assert_eq!(
                                got, expected,
                                "mismatch for k={k} tb={total_blocks} p={loss_rate} L={avg_burst} kf={is_keyframe}"
                            );
                        }
                    }
                }
            }
        }
    }
}
