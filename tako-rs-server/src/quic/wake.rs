use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Wake;
use std::task::Waker;

use futures_util::task::AtomicWaker;
use quinn_proto::StreamId;

use super::route::Inbox;
use super::udp::Datagram;

/// A stream of one connection, or the connection itself, by the connection's handle.
pub(crate) type Key = (usize, Option<StreamId>);

/// What came for a driver from elsewhere since it last looked: the streams whose wakers fired, so
/// a wake costs work on that stream only, and datagrams that reached other workers.
#[derive(Default)]
pub(crate) struct Ready {
  queue: Mutex<Queue>,
  any: AtomicBool,
  driver: AtomicWaker,
}

#[derive(Default)]
struct Queue {
  /// A key may outlive its stream; the driver treats it as a hint.
  keys: Vec<Key>,
  inbox: Inbox,
  /// The driver is gone.
  closed: bool,
}

impl Ready {
  pub(super) fn register(&self, waker: &Waker) {
    self.driver.register(waker);
  }

  /// Moves the woken keys into `keys` and the datagrams into `datagrams`.
  pub(super) fn take(&self, keys: &mut Vec<Key>, datagrams: &mut Vec<Datagram>) {
    if self.any.swap(false, Ordering::Acquire) {
      let mut queue = self.lock();
      keys.append(&mut queue.keys);
      let inbox = std::mem::take(&mut queue.inbox);
      drop(queue);
      datagrams.extend(inbox.into_datagrams());
    }
  }

  /// Leaves a copy of `datagram` for the driver; `false` once it is gone.
  pub(super) fn hand_over(&self, datagram: &Datagram) -> bool {
    let mut queue = self.lock();
    if queue.closed {
      return false;
    }
    queue.inbox.push(datagram);
    drop(queue);
    self.notify();
    true
  }

  /// The driver takes no more datagrams.
  pub(super) fn close(&self) {
    let mut queue = self.lock();
    queue.closed = true;
    queue.inbox = Inbox::default();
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
    self.lock().keys.push(key);
    self.notify();
  }

  /// The first of several wakes the driver; it takes them all.
  fn notify(&self) {
    if !self.any.swap(true, Ordering::AcqRel) {
      self.driver.wake();
    }
  }

  fn lock(&self) -> MutexGuard<'_, Queue> {
    self.queue.lock().unwrap_or_else(PoisonError::into_inner)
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
