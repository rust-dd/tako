//! An `Arc` counted on the cloning thread: a clone on the thread that made a handle counts on
//! that handle, and a clone anywhere else makes that thread a handle of its own.

use std::ops::Deref;
use std::sync::Arc;

use thread_local::ThreadLocal;

/// A thread's mark is its slot here, so a thread that reuses an exited thread's `ThreadLocal`
/// slots, and the copies they hold, also counts on that thread's handles.
static MARKS: ThreadLocal<u8> = ThreadLocal::new();

fn current_thread() -> usize {
  std::ptr::from_ref(MARKS.get_or_default()).addr()
}

pub(crate) struct LocalArc<T> {
  handle: Arc<Handle<T>>,
}

struct Handle<T> {
  shared: Arc<T>,
  thread: usize,
}

impl<T> LocalArc<T> {
  pub(crate) fn new(value: T) -> Self {
    Self {
      handle: Arc::new(Handle {
        shared: Arc::new(value),
        thread: current_thread(),
      }),
    }
  }

  /// The value's own `Arc`, whose count every thread shares.
  pub(crate) fn shared(&self) -> &Arc<T> {
    &self.handle.shared
  }
}

impl<T> Clone for LocalArc<T> {
  fn clone(&self) -> Self {
    let thread = current_thread();
    if self.handle.thread == thread {
      return Self {
        handle: Arc::clone(&self.handle),
      };
    }
    Self {
      handle: Arc::new(Handle {
        shared: Arc::clone(&self.handle.shared),
        thread,
      }),
    }
  }
}

impl<T> Deref for LocalArc<T> {
  type Target = T;

  fn deref(&self) -> &T {
    &self.handle.shared
  }
}
