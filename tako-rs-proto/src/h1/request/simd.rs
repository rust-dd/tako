//! Sixteen bytes in one step, with instructions every CPU of the target has.

/// How many bits of a [`refused`] mask stand for one byte.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
pub(super) const BITS: usize = 4;
#[cfg(not(all(target_arch = "aarch64", target_endian = "little")))]
pub(super) const BITS: usize = 1;

/// Marks the bytes a field value cannot hold: controls other than HTAB, and DEL.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[inline]
pub(super) fn refused(block: &[u8; 16]) -> u64 {
  use std::arch::aarch64 as neon;
  // SAFETY: NEON is part of the target's baseline, and `block` holds the 16 bytes loaded.
  unsafe {
    let bytes = neon::vld1q_u8(block.as_ptr());
    let controls = neon::vbicq_u8(
      neon::vcltq_u8(bytes, neon::vdupq_n_u8(b' ')),
      neon::vceqq_u8(bytes, neon::vdupq_n_u8(b'\t')),
    );
    let found = neon::vorrq_u8(controls, neon::vceqq_u8(bytes, neon::vdupq_n_u8(0x7F)));
    let nibbles = neon::vshrn_n_u16::<4>(neon::vreinterpretq_u16_u8(found));
    neon::vget_lane_u64::<0>(neon::vreinterpret_u64_u8(nibbles))
  }
}

/// Marks the bytes a field value cannot hold: controls other than HTAB, and DEL.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn refused(block: &[u8; 16]) -> u64 {
  use std::arch::x86_64 as sse;
  // SAFETY: SSE2 is part of the target's baseline, and `block` holds the 16 bytes loaded.
  let mask = unsafe {
    let bytes = sse::_mm_loadu_si128(block.as_ptr().cast());
    // SSE2 has no unsigned comparison: a byte is at most 0x1F if the smaller of the two is itself.
    let low = sse::_mm_cmpeq_epi8(sse::_mm_min_epu8(bytes, sse::_mm_set1_epi8(0x1F)), bytes);
    let controls = sse::_mm_andnot_si128(sse::_mm_cmpeq_epi8(bytes, sse::_mm_set1_epi8(9)), low);
    sse::_mm_movemask_epi8(sse::_mm_or_si128(
      controls,
      sse::_mm_cmpeq_epi8(bytes, sse::_mm_set1_epi8(0x7F)),
    ))
  };
  u64::from(mask as u32)
}

/// Marks the bytes a field value cannot hold: controls other than HTAB, and DEL.
#[cfg(not(any(
  target_arch = "x86_64",
  all(target_arch = "aarch64", target_endian = "little")
)))]
#[inline]
pub(super) fn refused(block: &[u8; 16]) -> u64 {
  const LOW: u64 = u64::from_ne_bytes([0x7F; 8]);
  const TOP: u64 = !LOW;
  let (words, _) = block.as_chunks::<8>();
  words.iter().rev().fold(0, |mask, word| {
    let word = u64::from_le_bytes(*word);
    let other_than = |byte: u8| {
      let differs = word ^ u64::from_ne_bytes([byte; 8]);
      ((differs & LOW) + LOW) | differs
    };
    // No sum carries into the next byte, so every flag is exact.
    let from_space = ((word & LOW) + u64::from_ne_bytes([0x60; 8])) | word;
    let flags = ((!from_space & other_than(b'\t')) | !other_than(0x7F)) & TOP;
    mask << 8 | (flags >> 7).wrapping_mul(0x0102_0408_1020_4080) >> 56
  })
}
