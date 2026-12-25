//! Localities: whether a session's future may move between threads.

use std::cell::RefCell;
use std::future::Future;
use std::ops::DerefMut;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use super::Local;
use super::Shared;
use crate::rt::NotLocal;

mod sealed {
  pub trait Sealed {}
}

/// Whether a session's future may move between threads: a [`Shared`] one may, a [`Local`] one
/// stays on the thread-per-core worker that started it and need not be `Send`.
pub trait Locality: sealed::Sealed + Sized + Send + Sync + 'static {
  /// State a session's handles share with its driver.
  #[doc(hidden)]
  type Cell<T>: Clone + Unpin;
  #[doc(hidden)]
  type Guard<'a, T: 'a>: DerefMut<Target = T>;
  /// A boxed task, such as a session handler its driver polls.
  #[doc(hidden)]
  type Task: Future<Output = ()> + 'static;
  /// Whether its tasks may be `!Send`.
  #[doc(hidden)]
  const LOCAL: bool;

  #[doc(hidden)]
  fn cell<T>(value: T) -> Self::Cell<T>;

  #[doc(hidden)]
  fn lock<T>(cell: &Self::Cell<T>) -> Self::Guard<'_, T>;

  /// A `Send` task as one of this locality's; it coerces, with no new box.
  #[doc(hidden)]
  fn task(task: Pin<Box<dyn Future<Output = ()> + Send>>) -> Self::Task;

  /// A `!Send` task as one of this locality's, which [`Shared`] refuses.
  #[doc(hidden)]
  fn local_task(task: Pin<Box<dyn Future<Output = ()>>>) -> Result<Self::Task, NotLocal>;
}

impl sealed::Sealed for Shared {}

impl Locality for Shared {
  type Cell<T> = Arc<Mutex<T>>;
  type Guard<'a, T: 'a> = std::sync::MutexGuard<'a, T>;
  type Task = Pin<Box<dyn Future<Output = ()> + Send>>;
  const LOCAL: bool = false;

  fn cell<T>(value: T) -> Self::Cell<T> {
    Arc::new(Mutex::new(value))
  }

  fn lock<T>(cell: &Self::Cell<T>) -> Self::Guard<'_, T> {
    // A panic while locked is caught by the session's driver, which still needs the state.
    cell.lock().unwrap_or_else(PoisonError::into_inner)
  }

  fn task(task: Pin<Box<dyn Future<Output = ()> + Send>>) -> Self::Task {
    task
  }

  fn local_task(_: Pin<Box<dyn Future<Output = ()>>>) -> Result<Self::Task, NotLocal> {
    Err(NotLocal)
  }
}

impl sealed::Sealed for Local {}

impl Locality for Local {
  type Cell<T> = Rc<RefCell<T>>;
  type Guard<'a, T: 'a> = std::cell::RefMut<'a, T>;
  type Task = Pin<Box<dyn Future<Output = ()>>>;
  const LOCAL: bool = true;

  fn cell<T>(value: T) -> Self::Cell<T> {
    Rc::new(RefCell::new(value))
  }

  fn lock<T>(cell: &Self::Cell<T>) -> Self::Guard<'_, T> {
    cell.borrow_mut()
  }

  fn task(task: Pin<Box<dyn Future<Output = ()> + Send>>) -> Self::Task {
    task
  }

  fn local_task(task: Pin<Box<dyn Future<Output = ()>>>) -> Result<Self::Task, NotLocal> {
    Ok(task)
  }
}
