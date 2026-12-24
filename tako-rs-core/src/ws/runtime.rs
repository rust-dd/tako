//! The WebSocket engine's shared state, and how it tells the driver's own sends apart.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

pub(crate) use crate::rt::Sleep;
pub(crate) use crate::rt::sleep;
pub(crate) use crate::rt::spawn;

/// State shared by a connection's `WebSocket` handles and its driver.
pub(crate) type Shared<T> = Arc<Mutex<T>>;

pub(crate) fn shared<T>(value: T) -> Shared<T> {
  Arc::new(Mutex::new(value))
}

pub(crate) fn lock<T>(shared: &Shared<T>) -> MutexGuard<'_, T> {
  // A handler panic is caught by the driver; the core stays usable for the close frame.
  shared.lock().unwrap_or_else(PoisonError::into_inner)
}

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
