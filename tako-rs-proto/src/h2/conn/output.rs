use std::collections::VecDeque;

use bytes::Bytes;
use bytes::BytesMut;

/// DATA payloads up to this size are copied after their frame head instead of queued apart.
pub(crate) const COPY_LIMIT: usize = 2048;

/// Bytes waiting for the socket: frame headers, control frames and small DATA payloads are
/// written into one buffer, larger payloads are queued as they are for a vectored write.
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
    if payload.len() <= COPY_LIMIT {
      self.scratch.extend_from_slice(&payload);
      return;
    }
    self.seal();
    self.chunks.push_back(payload);
  }

  pub(crate) fn push_slice(&mut self, payload: &[u8]) {
    self.scratch.extend_from_slice(payload);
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
