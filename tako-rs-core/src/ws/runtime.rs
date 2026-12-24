//! The WebSocket engine's shared state, and how it tells the driver's own sends apart.

use std::cell::Cell;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

#[cfg(feature = "compio")]
pub(crate) use local::Shared;
#[cfg(feature = "compio")]
pub(crate) use local::lock;
#[cfg(feature = "compio")]
pub(crate) use local::shared;
#[cfg(feature = "compio")]
pub(crate) use local::spawn;
#[cfg(not(feature = "compio"))]
pub(crate) use sendable::Shared;
#[cfg(not(feature = "compio"))]
pub(crate) use sendable::lock;
#[cfg(not(feature = "compio"))]
pub(crate) use sendable::shared;
#[cfg(not(feature = "compio"))]
pub(crate) use sendable::spawn;

pub(crate) use crate::rt::Sleep;
pub(crate) use crate::rt::sleep;

/// Tokio: handles may move between threads, so the state sits behind a mutex.
#[cfg(not(feature = "compio"))]
mod sendable {
  use std::sync::Arc;
  use std::sync::Mutex;
  use std::sync::MutexGuard;
  use std::sync::PoisonError;

  /// State shared by a connection's `WebSocket` handles and its driver.
  pub(crate) type Shared<T> = Arc<Mutex<T>>;

  pub(crate) fn shared<T>(value: T) -> Shared<T> {
    Arc::new(Mutex::new(value))
  }

  pub(crate) fn lock<T>(shared: &Shared<T>) -> MutexGuard<'_, T> {
    // A handler panic is caught by the driver; the core stays usable for the close frame.
    shared.lock().unwrap_or_else(PoisonError::into_inner)
  }

  pub(crate) use crate::rt::spawn;
}

/// Compio: a connection and its handler stay on one thread, so handlers may hold compio's
/// `!Send` owned-buffer types.
#[cfg(feature = "compio")]
mod local {
  use std::cell::RefCell;
  use std::cell::RefMut;
  use std::future::Future;
  use std::rc::Rc;

  /// State shared by a connection's `WebSocket` handles and its driver.
  pub(crate) type Shared<T> = Rc<RefCell<T>>;

  pub(crate) fn shared<T>(value: T) -> Shared<T> {
    Rc::new(RefCell::new(value))
  }

  pub(crate) fn lock<T>(shared: &Shared<T>) -> RefMut<'_, T> {
    shared.borrow_mut()
  }

  pub(crate) fn spawn(future: impl Future<Output = ()> + 'static) {
    compio::runtime::spawn(future).detach();
  }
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
