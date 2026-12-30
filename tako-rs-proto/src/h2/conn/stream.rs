use std::collections::HashMap;
use std::collections::VecDeque;
use std::hash::BuildHasherDefault;
use std::hash::Hasher;

use bytes::Bytes;

/// What a stream still has to send, in order.
#[derive(Debug)]
pub(crate) enum Pending {
  Data(Bytes, bool),
  /// Trailers stay unencoded until written, so HPACK state follows wire order.
  Trailers(Vec<(Bytes, Bytes, bool)>),
}

/// The request side of a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recv {
  Open,
  /// Still open, but the application no longer wants the body.
  Discarding,
  Closed,
}

#[derive(Debug)]
pub(crate) struct Stream {
  pub(crate) recv: Recv,
  /// We may still queue frames on it.
  pub(crate) send_open: bool,
  pub(crate) recv_window: i64,
  pub(crate) send_window: i64,
  pub(crate) unreleased: u32,
  pub(crate) expected_len: Option<u64>,
  pub(crate) received: u64,
  pub(crate) pending: VecDeque<Pending>,
  /// DATA bytes queued and not yet written.
  pub(crate) queued: usize,
  pub(crate) ready: bool,
  /// Calls of [`stalled`](super::Connection::stalled) since a window last let queued bytes out.
  pub(crate) quiet: u8,
}

impl Stream {
  pub(crate) fn new(recv_window: u32, send_window: u32) -> Self {
    Self {
      recv: Recv::Open,
      send_open: true,
      recv_window: i64::from(recv_window),
      send_window: i64::from(send_window),
      unreleased: 0,
      expected_len: None,
      received: 0,
      pending: VecDeque::new(),
      queued: 0,
      ready: false,
      quiet: 0,
    }
  }

  /// Both directions are finished and nothing is left to write.
  pub(crate) fn is_done(&self) -> bool {
    self.recv == Recv::Closed && !self.send_open && self.pending.is_empty()
  }
}

/// Client stream IDs are odd and increasing; Fibonacci hashing spreads them well enough.
#[derive(Debug, Default)]
pub struct IdHasher(u64);

impl Hasher for IdHasher {
  fn finish(&self) -> u64 {
    self.0
  }

  fn write(&mut self, bytes: &[u8]) {
    for &byte in bytes {
      self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
  }

  fn write_u32(&mut self, id: u32) {
    self.0 = u64::from(id).wrapping_mul(0x9e37_79b9_7f4a_7c15);
  }
}

/// A map keyed by stream ID, without the cost of a DoS-resistant hash: peers cannot choose
/// colliding IDs, as each new one must be higher than the last.
pub type StreamMap<V> = HashMap<u32, V, BuildHasherDefault<IdHasher>>;

pub(crate) type Streams = StreamMap<Stream>;

/// Stream IDs this side reset recently; frames still in flight for them are dropped quietly.
#[derive(Debug, Default)]
pub(crate) struct RecentResets {
  ids: [u32; 32],
  next: usize,
}

impl RecentResets {
  pub(crate) fn insert(&mut self, id: u32) {
    self.ids[self.next] = id;
    self.next = (self.next + 1) % self.ids.len();
  }

  pub(crate) fn contains(&self, id: u32) -> bool {
    id != 0 && self.ids.contains(&id)
  }
}
