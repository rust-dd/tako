//! Fans one transport wake-up out to every task waiting on it; a transport keeps a single waker.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::task::Context;
use std::task::Wake;
use std::task::Waker;

use smallvec::SmallVec;

pub(crate) struct Waiting(Mutex<SmallVec<[Waker; 2]>>);

impl Waiting {
  fn add(&self, waker: &Waker) {
    let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
    if !waiting.iter().any(|known| known.will_wake(waker)) {
      waiting.push(waker.clone());
    }
  }
}

impl Wake for Waiting {
  fn wake(self: Arc<Self>) {
    self.wake_by_ref();
  }

  fn wake_by_ref(self: &Arc<Self>) {
    let waiting = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
    for waker in waiting {
      waker.wake();
    }
  }
}

/// One waiting task is woken directly; the shared list takes over once a second one waits.
#[derive(Default)]
pub(crate) enum Fanout {
  #[default]
  Nobody,
  One(Waker),
  Many(Arc<Waiting>, Waker),
}

impl Fanout {
  /// Adds the task of `cx` to the waiters; poll the transport with the returned waker.
  pub(crate) fn register<'a>(&'a mut self, cx: &Context<'_>) -> &'a Waker {
    match self {
      Self::Nobody => *self = Self::One(cx.waker().clone()),
      Self::One(waker) if waker.will_wake(cx.waker()) => {}
      Self::One(first) => {
        let both = SmallVec::from_buf([first.clone(), cx.waker().clone()]);
        let waiting = Arc::new(Waiting(Mutex::new(both)));
        let waker = Waker::from(Arc::clone(&waiting));
        *self = Self::Many(waiting, waker);
      }
      Self::Many(waiting, _) => waiting.add(cx.waker()),
    }
    match self {
      Self::One(waker) | Self::Many(_, waker) => waker,
      Self::Nobody => unreachable!("registered above"),
    }
  }

  pub(crate) fn wake_all(&self) {
    match self {
      Self::Nobody => {}
      Self::One(waker) | Self::Many(_, waker) => waker.wake_by_ref(),
    }
  }
}
