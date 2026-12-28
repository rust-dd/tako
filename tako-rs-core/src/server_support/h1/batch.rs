//! How many response bytes a pipelining client gets in one write.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;

/// Response bytes that are written before the next pipelined request is answered.
const BATCH: usize = 24 << 10;
/// The same while clients leave too much unread, so that each of them holds little.
const SMALL_BATCH: usize = 4 << 10;
/// What all connections may hold beyond a small batch each before batches become small.
const MAX_HELD: usize = 16 << 20;

static HELD: AtomicUsize = AtomicUsize::new(0);

/// One connection's part of what all of them hold for clients that do not read.
#[derive(Default)]
pub(super) struct Held(usize);

impl Held {
  pub(super) fn batch() -> usize {
    if HELD.load(Relaxed) < MAX_HELD {
      BATCH
    } else {
      SMALL_BATCH
    }
  }

  /// Counts the `backlog` that a connection keeps while it waits for its socket.
  pub(super) fn set(&mut self, backlog: usize) {
    let held = backlog.min(2 * BATCH).saturating_sub(SMALL_BATCH);
    if held > self.0 {
      HELD.fetch_add(held - self.0, Relaxed);
    } else if held < self.0 {
      HELD.fetch_sub(self.0 - held, Relaxed);
    }
    self.0 = held;
  }
}

impl Drop for Held {
  fn drop(&mut self) {
    self.set(0);
  }
}
