//! The prefixed integers that HPACK and QPACK write (RFC 7541, section 5.1).

/// Passes the bytes of `value` with a `prefix`-bit prefix under `flags` to `put`.
#[inline]
pub(crate) fn encode(value: usize, prefix: u8, flags: u8, mut put: impl FnMut(u8)) {
  let max = (1usize << prefix) - 1;
  if value < max {
    put(flags | value as u8);
    return;
  }
  put(flags | max as u8);
  let mut rest = value - max;
  while rest >= 0x80 {
    put((rest & 0x7f) as u8 | 0x80);
    rest >>= 7;
  }
  put(rest as u8);
}
