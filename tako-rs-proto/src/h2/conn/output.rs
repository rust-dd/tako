use std::collections::VecDeque;

use bytes::Bytes;
use bytes::BytesMut;

/// Bytes waiting for the socket: frame headers and control frames are written into one buffer,
/// DATA payloads are queued as they are, so a vectored write sends them without a copy.
#[derive(Debug, Default)]
pub struct Output {
  scratch: BytesMut,
  chunks: VecDeque<Bytes>,
}

impl Output {
  pub(crate) fn buf(&mut self) -> &mut BytesMut {
    &mut self.scratch
  }

  pub(crate) fn push(&mut self, payload: Bytes) {
    self.seal();
    self.chunks.push_back(payload);
  }

  fn seal(&mut self) {
    if !self.scratch.is_empty() {
      self.chunks.push_back(self.scratch.split().freeze());
    }
  }

  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.scratch.is_empty() && self.chunks.is_empty()
  }

  /// Moves everything queued so far to `dst`, in write order.
  pub fn take(&mut self, dst: &mut Vec<Bytes>) {
    self.seal();
    dst.extend(self.chunks.drain(..));
  }
}
