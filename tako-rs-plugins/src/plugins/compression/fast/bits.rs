/// Bits on their way out, the first of them lowest.
#[derive(Clone, Copy, Default)]
pub(super) struct Bits {
  word: u64,
  pub(super) len: u32,
}

impl Bits {
  #[inline]
  pub(super) fn put(&mut self, bits: u32, len: u32) {
    self.word |= u64::from(bits) << self.len;
    self.len += len;
  }

  #[inline]
  pub(super) fn code(&mut self, code: Code) {
    self.put(code.bits.into(), code.len.into());
  }

  /// Writes the whole bytes there are, fewer than eight, to the start of `out`, and returns their
  /// number. `out` must have room for eight.
  #[inline]
  pub(super) fn write(&mut self, out: &mut [u8]) -> usize {
    let whole = self.len / 8;
    if let Some(eight) = out.first_chunk_mut::<8>() {
      *eight = self.word.to_le_bytes();
    }
    self.word >>= 8 * whole;
    self.len %= 8;
    whole as usize
  }

  /// Writes out all there is, up to a whole byte.
  pub(super) fn align(&mut self, out: &mut Vec<u8>) {
    self.len = self.len.next_multiple_of(8);
    let mut bytes = [0; 8];
    let whole = self.write(&mut bytes);
    out.extend_from_slice(&bytes[..whole]);
  }
}

/// A Huffman code with its first bit lowest. A symbol without a code has the length 0.
#[derive(Clone, Copy, Default)]
pub(super) struct Code {
  pub(super) bits: u16,
  pub(super) len: u16,
}
