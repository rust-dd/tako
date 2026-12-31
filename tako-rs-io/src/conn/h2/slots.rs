//! Slots whose memory and waker outlive the stream they serve, for the handlers and the response
//! bodies of one HTTP/2 connection.

use tako_rs_proto::h2::conn::StreamMap;

/// Slots kept however few are used.
const SMALL: usize = 8;

pub(super) struct Slots<T> {
  slots: Vec<T>,
  idle: Vec<u32>,
  by_stream: StreamMap<u32>,
  /// The most slots in use at once since the last [`trim`](Self::trim).
  peak: usize,
}

impl<T> Default for Slots<T> {
  fn default() -> Self {
    Self {
      slots: Vec::new(),
      idle: Vec::new(),
      by_stream: StreamMap::default(),
      peak: 0,
    }
  }
}

impl<T> Slots<T> {
  /// An idle slot, else the one `make` returns for its index.
  pub(super) fn acquire(&mut self, make: impl FnOnce(u32) -> T) -> (u32, &mut T) {
    let index = self.idle.pop().unwrap_or_else(|| {
      let index = self.slots.len() as u32;
      self.slots.push(make(index));
      index
    });
    self.peak = self.peak.max(self.slots.len() - self.idle.len());
    (index, &mut self.slots[index as usize])
  }

  /// Makes an acquired slot idle; its stream must be unbound.
  pub(super) fn release(&mut self, index: u32) {
    self.idle.push(index);
  }

  pub(super) fn get(&mut self, index: u32) -> Option<&mut T> {
    self.slots.get_mut(index as usize)
  }

  pub(super) fn bind(&mut self, stream_id: u32, index: u32) {
    self.by_stream.insert(stream_id, index);
  }

  pub(super) fn unbind(&mut self, stream_id: u32) -> Option<u32> {
    self.by_stream.remove(&stream_id)
  }

  /// Whether no stream is bound to a slot.
  pub(super) fn is_empty(&self) -> bool {
    self.by_stream.is_empty()
  }

  /// Once every slot is idle, frees those not needed since the last call, at most half of them:
  /// a client that opens its streams in bursts finds them again.
  pub(super) fn trim(&mut self) {
    if self.peak == 0 || self.idle.len() < self.slots.len() {
      return;
    }
    let keep = self.peak.max(self.slots.len() / 2).max(SMALL);
    self.peak = 0;
    if self.slots.len() > keep {
      self.slots.truncate(keep);
      self.slots.shrink_to_fit();
      self.idle.retain(|&index| (index as usize) < keep);
      self.idle.shrink_to_fit();
      self.by_stream.shrink_to(keep);
    }
  }
}
