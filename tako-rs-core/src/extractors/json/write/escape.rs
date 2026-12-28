//! Strings copied and escaped in one pass, sixteen bytes at a time, with instructions every CPU
//! of the target has.

/// What replaces each byte up to `\`, with its length last; the length is 0 for the bytes JSON
/// leaves alone.
static ESCAPES: [[u8; 8]; b'\\' as usize + 1] = {
  const HEX: &[u8; 16] = b"0123456789abcdef";
  let mut table = [[0; 8]; b'\\' as usize + 1];
  let mut byte = 0;
  while byte < 0x20 {
    table[byte] = *b"\\u0000\0\x06";
    table[byte][4] = HEX[byte >> 4];
    table[byte][5] = HEX[byte & 15];
    byte += 1;
  }
  let short = [
    (b'"', b'"'),
    (b'\\', b'\\'),
    (b'\n', b'n'),
    (b'\r', b'r'),
    (b'\t', b't'),
    (0x08, b'b'),
    (0x0C, b'f'),
  ];
  let mut at = 0;
  while at < short.len() {
    table[short[at].0 as usize] = [b'\\', short[at].1, 0, 0, 0, 0, 0, 2];
    at += 1;
  }
  table
};

const BLOCK: usize = 16;

/// Room for a block in which every byte is escaped and for the copy that runs past it.
pub(in crate::extractors::json) const SLACK: usize = 6 * BLOCK + BLOCK;

/// Appends `bytes`, escaped as `serde_json` does.
pub(super) fn escaped(out: &mut Vec<u8>, bytes: &[u8]) {
  // A copy may read the block behind its own, so the last whole one belongs to the tail.
  let whole = (bytes.len() / BLOCK).saturating_sub(1);
  let tail = &bytes[whole * BLOCK..];
  out.reserve(bytes.len() + SLACK);
  // SAFETY: the tail holds at least a block if `whole` is not 0.
  unsafe { blocks(out, bytes, whole, tail.len()) };
  let mut padded = [b' '; 3 * BLOCK];
  padded[..tail.len()].copy_from_slice(tail);
  let count = tail.len().div_ceil(BLOCK);
  // SAFETY: a tail has at most two blocks, and the array three.
  unsafe { blocks(out, &padded, count, 0) };
  out.truncate(out.len() - (count * BLOCK - tail.len()));
}

/// Appends the first `count` blocks of `bytes`, escaped; `later` bytes are to follow.
///
/// # Safety
///
/// Unless `count` is 0, `bytes` holds a block more, and `out` has room for all of them, `later`
/// and [`SLACK`].
unsafe fn blocks(out: &mut Vec<u8>, bytes: &[u8], count: usize, later: usize) {
  let mut len = out.len();
  let mut to = out.as_mut_ptr();
  for index in 0..count {
    // SAFETY: the caller guarantees the block and one more behind it.
    let from = unsafe { bytes.as_ptr().add(index * BLOCK) };
    // SAFETY: as above, for reading; there is room for a block and an escape past `len`.
    let mut mask = unsafe {
      copy(from, to.add(len));
      special(&*from.cast::<[u8; BLOCK]>())
    };
    if mask == 0 {
      len += BLOCK;
      continue;
    }
    let mut at = 0;
    while mask != 0 {
      let next = mask.trailing_zeros() as usize / BITS;
      mask &= mask - 1;
      len += next - at;
      at = next + 1;
      // SAFETY: `next` is below sixteen, so the copy ends within the block behind this one.
      // Each byte takes at most six, and `SLACK` has room for them and the last copy.
      unsafe {
        let escape = ESCAPES[usize::from(*from.add(next))];
        to.add(len).cast::<[u8; 8]>().write_unaligned(escape);
        len += usize::from(escape[7]);
        copy(from.add(at), to.add(len));
      }
    }
    len += BLOCK - at;
    // SAFETY: everything up to `len` is written.
    unsafe { out.set_len(len) };
    out.reserve((count - index - 1) * BLOCK + later + SLACK);
    to = out.as_mut_ptr();
  }
  // SAFETY: as above.
  unsafe { out.set_len(len) };
}

/// Copies a block.
///
/// # Safety
///
/// Both sides are valid for sixteen bytes.
#[inline]
unsafe fn copy(from: *const u8, to: *mut u8) {
  // SAFETY: guaranteed by the caller.
  unsafe {
    let block = from.cast::<[u8; BLOCK]>().read_unaligned();
    to.cast::<[u8; BLOCK]>().write_unaligned(block);
  }
}

/// How many bits of a [`special`] mask stand for one byte.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
const BITS: usize = 4;
#[cfg(not(all(target_arch = "aarch64", target_endian = "little")))]
const BITS: usize = 1;

/// Marks the bytes JSON escapes, controls, `"` and `\`, with one bit each.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[inline]
fn special(block: &[u8; BLOCK]) -> u64 {
  use std::arch::aarch64 as neon;
  // SAFETY: NEON is part of the target's baseline, and `block` holds the 16 bytes loaded.
  let nibbles = unsafe {
    let bytes = neon::vld1q_u8(block.as_ptr());
    // Flipping this bit puts `"` right behind the controls.
    let low = neon::vcltq_u8(
      neon::veorq_u8(bytes, neon::vdupq_n_u8(2)),
      neon::vdupq_n_u8(0x21),
    );
    let found = neon::vorrq_u8(low, neon::vceqq_u8(bytes, neon::vdupq_n_u8(b'\\')));
    let nibbles = neon::vshrn_n_u16::<4>(neon::vreinterpretq_u16_u8(found));
    neon::vget_lane_u64::<0>(neon::vreinterpret_u64_u8(nibbles))
  };
  nibbles & 0x8888_8888_8888_8888
}

/// Marks the bytes JSON escapes, controls, `"` and `\`, with one bit each.
#[cfg(target_arch = "x86_64")]
#[inline]
fn special(block: &[u8; BLOCK]) -> u64 {
  use std::arch::x86_64 as sse;
  // SAFETY: SSE2 is part of the target's baseline, and `block` holds the 16 bytes loaded.
  let mask = unsafe {
    let bytes = sse::_mm_loadu_si128(block.as_ptr().cast());
    // Flipping this bit puts `"` right behind the controls. SSE2 has no unsigned comparison: a
    // byte is at most 0x20 if the smaller of the two is itself.
    let flipped = sse::_mm_xor_si128(bytes, sse::_mm_set1_epi8(2));
    let low = sse::_mm_cmpeq_epi8(
      sse::_mm_min_epu8(flipped, sse::_mm_set1_epi8(0x20)),
      flipped,
    );
    let backslash = sse::_mm_cmpeq_epi8(bytes, sse::_mm_set1_epi8(b'\\' as i8));
    sse::_mm_movemask_epi8(sse::_mm_or_si128(low, backslash))
  };
  u64::from(mask as u32)
}

/// Marks the bytes JSON escapes, controls, `"` and `\`, with one bit each.
#[cfg(not(any(
  target_arch = "x86_64",
  all(target_arch = "aarch64", target_endian = "little")
)))]
#[inline]
fn special(block: &[u8; BLOCK]) -> u64 {
  block.iter().rev().fold(0, |mask, byte| {
    mask << 1 | u64::from(matches!(byte, 0..0x20 | b'"' | b'\\'))
  })
}
