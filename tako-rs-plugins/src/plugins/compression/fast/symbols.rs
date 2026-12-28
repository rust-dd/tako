//! The symbols of match lengths and distances, with their extra bits (RFC 1951, section 3.2.5).

/// The last two take part in the fixed codes but never occur.
pub(super) const LITERALS: usize = 288;
pub(super) const DISTANCES: usize = 30;
pub(super) const END_OF_BLOCK: usize = 256;

#[derive(Clone, Copy)]
pub(super) struct Length {
  pub(super) symbol: u16,
  pub(super) extra: u8,
  pub(super) extra_bits: u8,
}

/// By match length less 3.
pub(super) static LENGTHS: [Length; 256] = {
  let longest = Length {
    symbol: 285,
    extra: 0,
    extra_bits: 0,
  };
  let mut lengths = [longest; 256];
  let mut length = 0u32;
  while length < 255 {
    let extra_bits = if length < 8 { 0 } else { length.ilog2() - 2 };
    lengths[length as usize] = Length {
      symbol: 257 + (4 * extra_bits + (length >> extra_bits)) as u16,
      extra: (length & ((1 << extra_bits) - 1)) as u8,
      extra_bits: extra_bits as u8,
    };
    length += 1;
  }
  lengths
};

/// The symbol of a match distance less 1, and the number of its extra bits.
#[inline]
pub(super) fn distance(distance: u32) -> (usize, u32) {
  let extra_bits = (distance | 2).ilog2() - 1;
  let symbol = 2 * extra_bits + (distance >> extra_bits);
  (symbol as usize, extra_bits)
}

/// The extra bits of each length symbol from 257 on.
pub(super) const fn length_extra(symbol: usize) -> u32 {
  match symbol {
    265..285 => (symbol as u32 - 261) / 4,
    _ => 0,
  }
}

pub(super) const fn distance_extra(symbol: usize) -> u32 {
  (symbol as u32 / 2).saturating_sub(1)
}
