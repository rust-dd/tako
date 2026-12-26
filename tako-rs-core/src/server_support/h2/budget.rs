//! Response bytes that wait for a peer, for its flow-control windows or for room in its socket,
//! counted across the process.

use std::cell::Cell;
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use tako_rs_proto::h2::conn::Connection;

use crate::server_support::wire::RESPONSE_BUFFER;

/// How long a peer counts as reading after it last let bytes out.
const READING: Duration = Duration::from_secs(1);

/// Takes the place of `RESPONSE_BUFFER` while the process holds more than its budget.
const TIGHT_BUFFER: usize = 16 << 10;

/// A thread publishes its connections' changes once they add up to this, so the shared count is
/// written rarely and is off by less than this per thread.
const BATCH: isize = 64 << 10;

/// On a line of its own, as every thread writes it now and then.
#[repr(align(128))]
struct Held(AtomicIsize);

static HELD: Held = Held(AtomicIsize::new(0));

/// This thread's change to `HELD` not yet published; a thread that exits publishes the rest.
struct Unpublished(Cell<isize>);

impl Drop for Unpublished {
  fn drop(&mut self) {
    HELD.0.fetch_add(self.0.get(), Ordering::Relaxed);
  }
}

thread_local! {
  static UNPUBLISHED: Unpublished = const { Unpublished(Cell::new(0)) };
}

fn add(delta: isize) {
  let publish = UNPUBLISHED
    .try_with(|pending| {
      let sum = pending.0.get() + delta;
      let keep = sum.abs() < BATCH;
      pending.0.set(if keep { sum } else { 0 });
      if keep { 0 } else { sum }
    })
    .unwrap_or(delta);
  if publish != 0 {
    HELD.0.fetch_add(publish, Ordering::Relaxed);
  }
}

/// The process count as this thread sees it: exact for its own connections.
fn total() -> isize {
  let pending = UNPUBLISHED.try_with(|pending| pending.0.get());
  HELD.0.load(Ordering::Relaxed) + pending.unwrap_or(0)
}

fn signed(bytes: usize) -> isize {
  isize::try_from(bytes).unwrap_or(isize::MAX)
}

/// When a wrapping count of the times a peer let bytes out was last seen to change.
#[derive(Default)]
struct Progress {
  count: u32,
  at: Option<Instant>,
}

impl Progress {
  fn is_recent(&mut self, count: u32) -> bool {
    if count != self.count {
      self.count = count;
      self.at = Some(crate::rt::now());
      return true;
    }
    self
      .at
      .is_some_and(|at| crate::rt::now().duration_since(at) < READING)
  }
}

/// One connection's share of the process's held bytes, and when its peer last read.
pub(super) struct Budget {
  limit: Option<usize>,
  charged: usize,
  /// Bytes the socket had not taken when the last poll ended.
  unsent: usize,
  /// Bumped, wrapping, each time the socket took bytes.
  writes: u32,
  window: Progress,
  socket: Progress,
}

impl Budget {
  pub(super) fn new(limit: Option<usize>) -> Self {
    Self {
      limit,
      charged: 0,
      unsent: 0,
      writes: 0,
      window: Progress::default(),
      socket: Progress::default(),
    }
  }

  /// The socket took bytes.
  pub(super) fn wrote(&mut self) {
    self.writes = self.writes.wrapping_add(1);
  }

  /// Ends a poll: brings this connection's share of the process count to what still waits.
  pub(super) fn charge(&mut self, engine: &Connection) {
    self.unsent = engine.backlog();
    self.share(engine.held() + self.unsent);
  }

  fn share(&mut self, bytes: usize) {
    if bytes != self.charged {
      add(signed(bytes) - signed(self.charged));
      self.charged = bytes;
    }
  }

  /// Bytes that may wait for the socket before response bodies are polled again.
  pub(super) fn response_buffer(&self) -> usize {
    match self.limit {
      Some(limit) if total() > signed(limit) => TIGHT_BUFFER,
      _ => RESPONSE_BUFFER,
    }
  }

  /// Whether a new stream is refused: the process holds more than its budget, and this connection
  /// has bytes waiting for a window or for its socket that has not let any out lately.
  pub(super) fn refuses(&mut self, engine: &Connection) -> bool {
    let Some(limit) = self.limit else {
      return false;
    };
    let held = engine.held();
    // What this poll added to an empty backlog may still go out at once.
    let unsent = if self.unsent > 0 { engine.backlog() } else { 0 };
    if held + unsent == 0 {
      return false;
    }
    let total = total() - signed(self.charged) + signed(held + unsent);
    total > signed(limit)
      && (held > 0 && !self.window.is_recent(engine.credited())
        || unsent > 0 && !self.socket.is_recent(self.writes))
  }
}

impl Drop for Budget {
  fn drop(&mut self) {
    self.share(0);
  }
}
