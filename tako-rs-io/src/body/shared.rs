use bytes::Buf;
use bytes::Bytes;

/// A decoder's view of a whole message: read like a slice, while the `Bytes` cut from it share
/// its memory.
#[doc(hidden)]
pub struct SharedBuf<'a> {
  rest: &'a [u8],
  whole: &'a Bytes,
}

impl<'a> SharedBuf<'a> {
  pub fn new(message: &'a Bytes) -> Self {
    Self {
      rest: message,
      whole: message,
    }
  }
}

impl Buf for SharedBuf<'_> {
  #[inline]
  fn remaining(&self) -> usize {
    self.rest.len()
  }

  #[inline]
  fn chunk(&self) -> &[u8] {
    self.rest
  }

  #[inline]
  fn advance(&mut self, count: usize) {
    self.rest = &self.rest[count..];
  }

  #[inline]
  fn copy_to_bytes(&mut self, len: usize) -> Bytes {
    let (part, rest) = self.rest.split_at(len);
    self.rest = rest;
    self.whole.slice_ref(part)
  }
}
