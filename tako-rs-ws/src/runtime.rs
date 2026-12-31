//! The WebSocket engine's timers, and how it tells the driver's own sends apart.

use std::cell::Cell;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

pub(crate) use tako_rs_io::rt::Sleep;
pub(crate) use tako_rs_io::rt::sleep;

/// The driver while it polls the handler: sends from there are queued until it yields. A Tokio
/// task id identifies it; outside Tokio, as on compio, which runs a task on one thread, the
/// thread does.
#[derive(Default)]
pub(crate) struct Owner {
  task: Option<tokio::task::Id>,
  thread: Option<u64>,
  polling: bool,
}

impl Owner {
  pub(crate) fn enter(&mut self) {
    if self.task.is_none() && self.thread.is_none() {
      self.task = tokio::task::try_id();
      if self.task.is_none() {
        self.thread = Some(thread_id());
      }
    }
    self.polling = true;
  }

  pub(crate) fn leave(&mut self) {
    self.polling = false;
  }

  pub(crate) fn is_current(&self) -> bool {
    self.polling
      && match (self.task, self.thread) {
        (Some(task), _) => tokio::task::try_id() == Some(task),
        (None, Some(thread)) => thread_id() == thread,
        (None, None) => false,
      }
  }
}

/// A number for the calling thread, cheaper than `thread::current`, which clones a handle.
fn thread_id() -> u64 {
  static NEXT: AtomicU64 = AtomicU64::new(1);
  thread_local! {
    static ID: Cell<u64> = const { Cell::new(0) };
  }
  ID.with(|id| {
    if id.get() == 0 {
      id.set(NEXT.fetch_add(1, Ordering::Relaxed));
    }
    id.get()
  })
}
