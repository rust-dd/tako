//! What wakers tell one HTTP/2 connection: which handlers, response bodies and uploads to look
//! at, so a wake-up costs what woke and not what is open.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Wake;
use std::task::Waker;

use futures_util::task::AtomicWaker;
use parking_lot::Mutex;

/// What a waker stands for: a slot of the handlers or bodies, or the stream of an upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Key {
  Handler(u32),
  Body(u32),
  Upload(u32),
}

#[derive(Default)]
struct Woken {
  keys: Vec<Key>,
  /// The connection is being polled and looks at `keys` before it waits, so the task needs no
  /// wake-up.
  polling: bool,
}

#[derive(Default)]
struct Shared {
  woken: Mutex<Woken>,
  task: AtomicWaker,
}

struct KeyWaker {
  key: Key,
  /// `key` is in the list, or was taken from it and not looked at yet.
  queued: AtomicBool,
  shared: Arc<Shared>,
}

impl Wake for KeyWaker {
  fn wake(self: Arc<Self>) {
    self.wake_by_ref();
  }

  fn wake_by_ref(self: &Arc<Self>) {
    if self.queued.swap(true, Ordering::AcqRel) {
      return;
    }
    let mut woken = self.shared.woken.lock();
    woken.keys.push(self.key);
    let waiting = !woken.polling;
    drop(woken);
    if waiting {
      self.shared.task.wake();
    }
  }
}

/// The waker of one key.
pub(super) struct KeyWake {
  state: Arc<KeyWaker>,
  waker: Waker,
}

impl KeyWake {
  /// The waker to look at the key with; from here on, a wake queues the key again.
  pub(super) fn arm(&self) -> &Waker {
    // A waker that found the flag set did not queue the key; the swap reads its write, so what
    // is looked at next includes what that waker saw.
    if self.state.queued.load(Ordering::Relaxed) {
      self.state.queued.swap(false, Ordering::AcqRel);
    }
    &self.waker
  }
}

/// The keys woken and not yet looked at. A poll calls [`begin`](Self::begin) once anything holds a
/// waker, and [`rest`](Self::rest) or [`leave`](Self::leave) before it returns `Pending`.
#[derive(Default)]
pub(super) struct Wakes {
  shared: Arc<Shared>,
  /// This poll called `begin`; `Woken::polling` is only true while this is.
  begun: bool,
  spare: Vec<Key>,
}

impl Wakes {
  pub(super) fn waker(&self, key: Key) -> KeyWake {
    let state = Arc::new(KeyWaker {
      key,
      queued: AtomicBool::new(false),
      shared: Arc::clone(&self.shared),
    });
    KeyWake {
      waker: Waker::from(Arc::clone(&state)),
      state,
    }
  }

  /// Registers the task and stops wakers from waking it until the poll ends.
  pub(super) fn begin(&mut self, cx: &Context<'_>) {
    if !self.begun {
      self.begun = true;
      self.shared.task.register(cx.waker());
      self.shared.woken.lock().polling = true;
    }
  }

  /// Whether wakers leave the task alone because this poll still looks at their keys.
  pub(super) fn is_polling(&self) -> bool {
    self.begun
  }

  /// The keys woken since the last call; hand the list back with [`recycle`](Self::recycle).
  pub(super) fn take(&mut self) -> Vec<Key> {
    let mut keys = std::mem::take(&mut self.spare);
    std::mem::swap(&mut self.shared.woken.lock().keys, &mut keys);
    keys
  }

  pub(super) fn recycle(&mut self, mut keys: Vec<Key>) {
    keys.clear();
    self.spare = keys;
  }

  /// Ends the poll, unless a key was woken since the last [`take`](Self::take); `true` when the
  /// connection may wait.
  pub(super) fn rest(&mut self) -> bool {
    if self.begun {
      let mut woken = self.shared.woken.lock();
      woken.polling = !woken.keys.is_empty();
      self.begun = woken.polling;
    }
    !self.begun
  }

  /// Ends the poll on any path; keys nobody looked at wake the task.
  pub(super) fn leave(&mut self, cx: &Context<'_>) {
    if !self.rest() {
      self.begun = false;
      self.shared.woken.lock().polling = false;
      cx.waker().wake_by_ref();
    }
  }
}
