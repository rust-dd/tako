//! Response bytes that wait for a peer's flow-control window, counted across the process.

use std::cell::Cell;
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use tako_rs_proto::h2::conn::Connection;

/// How long a peer counts as reading after its window credit last let held bytes out.
const READING: Duration = Duration::from_secs(1);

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

/// One connection's share of the process's held bytes, and when its peer last read.
pub(super) struct Budget {
  limit: Option<usize>,
  charged: usize,
  credited: u32,
  read_at: Option<Instant>,
}

impl Budget {
  pub(super) fn new(limit: Option<usize>) -> Self {
    Self {
      limit,
      charged: 0,
      credited: 0,
      read_at: None,
    }
  }

  /// Brings this connection's share of the process count to `held`.
  pub(super) fn charge(&mut self, held: usize) {
    if held != self.charged {
      add(signed(held) - signed(self.charged));
      self.charged = held;
    }
  }

  /// Whether a new stream is refused: the process holds more than its budget, this connection
  /// holds bytes its peer's window keeps back, and the peer has not opened a window lately.
  pub(super) fn refuses(&mut self, engine: &Connection) -> bool {
    let held = engine.held();
    if held == 0 {
      return false;
    }
    let Some(limit) = self.limit else {
      return false;
    };
    let total = total() - signed(self.charged) + signed(held);
    total > signed(limit) && !self.reading(engine.credited())
  }

  fn reading(&mut self, credited: u32) -> bool {
    if credited != self.credited {
      self.credited = credited;
      self.read_at = Some(crate::rt::now());
      return true;
    }
    self
      .read_at
      .is_some_and(|at| crate::rt::now().duration_since(at) < READING)
  }
}

impl Drop for Budget {
  fn drop(&mut self) {
    self.charge(0);
  }
}
