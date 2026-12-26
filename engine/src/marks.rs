//! Looks for bytes in a text, many at once.

/// How often each of these bytes occurs.
pub fn count<const N: usize>(bytes: &[u8], of: [u8; N]) -> [usize; N] {
    let mut out = [0; N];
    // A byte has room for the sum of so many, which is much faster than a larger number.
    for part in bytes.chunks(240) {
        for (out, b) in out.iter_mut().zip(of) {
            *out += part.iter().fold(0u8, |n, c| n + (*c == b) as u8) as usize;
        }
    }
    out
}

/// One bit for each of 64 bytes that is one of these.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub fn marks<const N: usize>(bytes: &[u8; 64], of: [u8; N]) -> [u64; N] {
    use std::arch::aarch64::*;
    // Every such processor can do this, and all four loads are within the 64 bytes.
    unsafe {
        let v = [0, 16, 32, 48].map(|at| vld1q_u8(bytes.as_ptr().add(at)));
        let weights = vreinterpretq_u8_u64(vdupq_n_u64(0x8040_2010_0804_0201));
        of.map(|b| {
            let [a, b, c, d] = v.map(|v| vandq_u8(vceqq_u8(v, vdupq_n_u8(b)), weights));
            let sum = vpaddq_u8(vpaddq_u8(a, b), vpaddq_u8(c, d));
            vgetq_lane_u64::<0>(vreinterpretq_u64_u8(vpaddq_u8(sum, sum)))
        })
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub fn marks<const N: usize>(bytes: &[u8; 64], of: [u8; N]) -> [u64; N] {
    use std::arch::x86_64::*;
    // Every such processor can do this, and all four loads are within the 64 bytes.
    unsafe {
        let v = [0, 16, 32, 48].map(|at| _mm_loadu_si128(bytes.as_ptr().add(at).cast()));
        of.map(|b| {
            let [a, b, c, d] = v.map(|v| _mm_movemask_epi8(_mm_cmpeq_epi8(v, _mm_set1_epi8(b as i8))) as u32 as u64);
            a | b << 16 | c << 32 | d << 48
        })
    }
}

#[cfg(target_feature = "simd128")]
#[inline(always)]
pub fn marks<const N: usize>(bytes: &[u8; 64], of: [u8; N]) -> [u64; N] {
    use std::arch::wasm32::*;
    // All four loads are within the 64 bytes.
    let v = [0, 16, 32, 48].map(|at| unsafe { v128_load(bytes.as_ptr().add(at).cast()) });
    of.map(|b| {
        let [a, b, c, d] = v.map(|v| u8x16_bitmask(u8x16_eq(v, u8x16_splat(b))) as u64);
        a | b << 16 | c << 32 | d << 48
    })
}

/// The same for all others, eight bytes at a time.
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64", target_feature = "simd128")))]
#[inline(always)]
pub fn marks<const N: usize>(bytes: &[u8; 64], of: [u8; N]) -> [u64; N] {
    const LOW: u64 = u64::from_ne_bytes([0x7f; 8]);
    let words = bytes.as_chunks::<8>().0;
    of.map(|b| {
        let one = |(i, w): (usize, &[u8; 8])| {
            let x = u64::from_le_bytes(*w) ^ u64::from_ne_bytes([b; 8]);
            let hits = !(((x & LOW) + LOW) | x | LOW);
            // Brings the top bits of all bytes together.
            ((hits >> 7).wrapping_mul(0x0102_0408_1020_4080) >> 56) << (i * 8)
        };
        words.iter().enumerate().map(one).fold(0, |all, m| all | m)
    })
}

/// 64 bytes from a place on. What comes after the end counts as line breaks.
#[inline(always)]
pub fn near(d: &[u8], at: usize) -> [u8; 64] {
    let rest = d.get(at..).unwrap_or_default();
    rest.first_chunk().copied().unwrap_or_else(|| {
        let mut bytes = [b'\n'; 64];
        bytes[..rest.len()].copy_from_slice(rest);
        bytes
    })
}

/// For each bit whether an odd number of bits is set up to there.
#[inline(always)]
pub fn odd(mut bits: u64) -> u64 {
    for by in [1, 2, 4, 8, 16, 32] {
        bits ^= bits << by;
    }
    bits
}

/// The first byte from a place on that is one of some. None if the text ends within 16 bytes before one is found.
#[inline(always)]
pub fn first(d: &[u8], mut at: usize, is_one: impl Fn(u8) -> bool) -> Option<usize> {
    loop {
        let near: &[u8; 16] = d.get(at..at + 16)?.first_chunk()?;
        let hits = u128::from_le_bytes(near.map(|c| if is_one(c) { 0xff } else { 0 }));
        if hits != 0 {
            return Some(at + hits.trailing_zeros() as usize / 8);
        }
        at += 16;
    }
}

/// The same up to the end of the text.
#[inline(always)]
pub fn find(d: &[u8], at: usize, is_one: impl Fn(u8) -> bool) -> Option<usize> {
    first(d, at, &is_one).or_else(|| (at.max(d.len().saturating_sub(15))..d.len()).find(|i| is_one(d[*i])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_first() {
        let d = b"0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(first(d, 0, |c| c == b'f'), Some(15));
        assert_eq!(first(d, 1, |c| c == b'0'), Some(16));
        assert_eq!(first(d, 16, |c| c == b'x'), None);
        for len in 0..d.len() {
            for at in 0..=len {
                let want = d[at..len].iter().position(|c| *c == b'c').map(|i| at + i);
                assert_eq!(find(&d[..len], at, |c| c == b'c'), want);
            }
        }
        assert_eq!(odd(0b1001_0010), !0 << 7 | 0b0000_1110);
    }
}
