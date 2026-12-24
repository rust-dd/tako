use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Wake;
use std::task::Waker;

use futures_util::task::AtomicWaker;
use quinn_proto::StreamId;

/// A stream of one connection, or the connection itself, by the connection's handle.
pub(crate) type Key = (usize, Option<StreamId>);

/// Streams whose wakers fired since the driver last looked, so a wake costs the driver work on
/// that stream only. A key may outlive its stream; the driver treats it as a hint.
#[derive(Default)]
pub(crate) struct Ready {
  keys: Mutex<Vec<Key>>,
  any: AtomicBool,
  driver: AtomicWaker,
}

impl Ready {
  pub(super) fn register(&self, waker: &Waker) {
    self.driver.register(waker);
  }

  /// Moves the woken keys into `into`.
  pub(super) fn take(&self, into: &mut Vec<Key>) {
    if self.any.swap(false, Ordering::Acquire) {
      into.append(&mut self.keys.lock().unwrap_or_else(PoisonError::into_inner));
    }
  }

  /// A waker that queues stream `id` of `conn` and wakes the driver.
  pub(crate) fn waker(self: &Arc<Self>, conn: usize, id: StreamId) -> Waker {
    self.key_waker((conn, Some(id)))
  }

  /// A waker for connection `conn` as a whole.
  pub(crate) fn conn_waker(self: &Arc<Self>, conn: usize) -> Waker {
    self.key_waker((conn, None))
  }

  fn key_waker(self: &Arc<Self>, key: Key) -> Waker {
    Waker::from(Arc::new(StreamWake {
      ready: Arc::clone(self),
      key,
    }))
  }

  fn push(&self, key: Key) {
    self
      .keys
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .push(key);
    self.any.store(true, Ordering::Release);
    self.driver.wake();
  }
}

struct StreamWake {
  ready: Arc<Ready>,
  key: Key,
}

impl Wake for StreamWake {
  fn wake(self: Arc<Self>) {
    self.wake_by_ref();
  }

  fn wake_by_ref(self: &Arc<Self>) {
    self.ready.push(self.key);
  }
}
