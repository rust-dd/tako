use std::collections::VecDeque;
use std::io::IoSlice;

use bytes::Buf;
use bytes::Bytes;

/// DATA payloads up to this size are copied after their frame head instead of queued apart.
pub(crate) const COPY_LIMIT: usize = 2048;
/// Written bytes at the front of `scratch` that a socket taking no more may leave there.
const WRITTEN_KEPT: usize = 16 << 10;

/// Bytes waiting for the socket: frame headers, control frames and small DATA payloads are
/// written into one buffer, larger payloads are queued as they are for a vectored write.
#[derive(Debug, Default)]
pub struct Output {
  scratch: Vec<u8>,
  /// Bytes of `scratch` already written.
  sent: usize,
  payloads: VecDeque<Payload>,
  /// Bytes in `payloads`.
  queued: usize,
}

#[derive(Debug)]
struct Payload {
  /// Where in `scratch` the bytes to write before it end.
  after: usize,
  data: Bytes,
}

impl Output {
  pub(crate) fn buf(&mut self) -> &mut Vec<u8> {
    &mut self.scratch
  }

  pub(crate) fn push(&mut self, payload: Bytes) {
    if payload.len() <= COPY_LIMIT {
      self.scratch.extend_from_slice(&payload);
      return;
    }
    self.queued += payload.len();
    self.payloads.push_back(Payload {
      after: self.scratch.len(),
      data: payload,
    });
  }

  pub(crate) fn push_slice(&mut self, payload: &[u8]) {
    self.scratch.extend_from_slice(payload);
  }

  /// Bytes not written yet.
  #[must_use]
  pub fn len(&self) -> usize {
    self.scratch.len() - self.sent + self.queued
  }

  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  /// Bytes of memory its buffers take, payloads aside.
  #[must_use]
  pub fn capacity(&self) -> usize {
    self.scratch.capacity() + self.payloads.capacity() * size_of::<Payload>()
  }

  /// The bytes to write when they are one run, else `None`.
  #[must_use]
  pub fn single(&self) -> Option<&[u8]> {
    self.payloads.is_empty().then(|| &self.scratch[self.sent..])
  }

  /// Points `slices` at the bytes to write next, in order, and returns how many it used.
  pub fn slices<'a>(&'a self, slices: &mut [IoSlice<'a>]) -> usize {
    let mut used = 0;
    let mut from = self.sent;
    let runs = self
      .payloads
      .iter()
      .map(|payload| (payload.after, &payload.data[..]))
      .chain([(self.scratch.len(), &[][..])]);
    for (after, data) in runs {
      for run in [&self.scratch[from..after], data] {
        if run.is_empty() {
          continue;
        }
        let Some(slice) = slices.get_mut(used) else {
          return used;
        };
        *slice = IoSlice::new(run);
        used += 1;
      }
      from = after;
    }
    used
  }

  /// Drops the first `written` bytes, at most [`len`](Self::len), which the socket took.
  pub fn advance(&mut self, mut written: usize) {
    while let Some(payload) = self.payloads.front_mut() {
      let head = payload.after - self.sent;
      if written < head {
        break;
      }
      written -= head;
      self.sent = payload.after;
      let taken = written.min(payload.data.len());
      payload.data.advance(taken);
      self.queued -= taken;
      written -= taken;
      if !payload.data.is_empty() {
        break;
      }
      self.payloads.pop_front();
    }
    self.sent += written;
    if self.is_empty() {
      self.scratch.clear();
      self.sent = 0;
    } else if self.sent >= WRITTEN_KEPT && self.sent * 2 >= self.scratch.len() {
      self.scratch.drain(..self.sent);
      for payload in &mut self.payloads {
        payload.after -= self.sent;
      }
      self.sent = 0;
    }
  }
}
