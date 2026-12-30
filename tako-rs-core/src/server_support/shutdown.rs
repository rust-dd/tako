use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

use super::wire::LINGER_QUIET;

/// How far a shutdown has come for an HTTP/1.1 connection without a request in flight. HTTP/2
/// tells its clients at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
  #[default]
  Serving,
  /// It answers one more request, which may be on its way, and closes then.
  LastRequest,
  /// It closes, unless its client has not sent the first request yet.
  FirstRequest,
  /// It closes.
  Closing,
}

impl Stage {
  /// The stages before [`Stage::Closing`] and how long each lasts, a tenth of a second and most of
  /// one; less if the whole shutdown must end within `left`, which includes closing.
  pub fn graces(left: Duration) -> [(Self, Duration); 2] {
    const LAST: Duration = Duration::from_millis(100);
    const FIRST: Duration = Duration::from_millis(900);
    let left = left.saturating_sub(LINGER_QUIET) / 4;
    [
      (Self::LastRequest, LAST.min(left)),
      (Self::FirstRequest, FIRST.min(left)),
    ]
  }
}

/// Graceful shutdown for connections; each registers its task once and then only loads a flag,
/// so the request path takes no lock.
#[derive(Default)]
pub struct ShutdownSignal {
  stage: AtomicU8,
  slots: Mutex<Slots>,
}

#[derive(Default)]
struct Slots {
  wakers: Vec<Option<Waker>>,
  free: Vec<usize>,
}

impl ShutdownSignal {
  /// Moves the shutdown on to its end and wakes every registered connection.
  pub fn trigger(&self) {
    self.enter(Stage::Closing);
  }

  /// Moves the shutdown on to `stage`, never back, and wakes every registered connection.
  pub fn enter(&self, stage: Stage) {
    self.stage.fetch_max(stage as u8, Ordering::Release);
    for waker in self.lock().wakers.iter().flatten() {
      waker.wake_by_ref();
    }
  }

  pub fn is_triggered(&self) -> bool {
    self.stage() == Stage::Closing
  }

  fn stage(&self) -> Stage {
    match self.stage.load(Ordering::Acquire) {
      0 => Stage::Serving,
      1 => Stage::LastRequest,
      2 => Stage::FirstRequest,
      _ => Stage::Closing,
    }
  }

  fn register(&self, waker: &Waker) -> usize {
    let mut slots = self.lock();
    if let Some(slot) = slots.free.pop() {
      slots.wakers[slot] = Some(waker.clone());
      slot
    } else {
      slots.wakers.push(Some(waker.clone()));
      slots.wakers.len() - 1
    }
  }

  fn update(&self, slot: usize, waker: &Waker) {
    self.lock().wakers[slot] = Some(waker.clone());
  }

  fn deregister(&self, slot: usize) {
    let mut slots = self.lock();
    slots.wakers[slot] = None;
    slots.free.push(slot);
  }

  fn lock(&self) -> MutexGuard<'_, Slots> {
    self.slots.lock().unwrap_or_else(PoisonError::into_inner)
  }
}

/// Resolves once the signal triggers; it registers its task once, not on every wake.
pub(crate) struct Watch {
  signal: Arc<ShutdownSignal>,
  slot: Option<usize>,
  waker: Option<Waker>,
}

impl Watch {
  pub(crate) fn new(signal: Arc<ShutdownSignal>) -> Self {
    Self {
      signal,
      slot: None,
      waker: None,
    }
  }

  pub(crate) fn triggered(&mut self, cx: &Context<'_>) -> bool {
    self.stage(cx) == Stage::Closing
  }

  /// Registers before it loads the stage: a trigger in between wakes the task.
  pub(crate) fn stage(&mut self, cx: &Context<'_>) -> Stage {
    self.observe(cx.waker());
    self.signal.stage()
  }

  fn observe(&mut self, current: &Waker) {
    match (self.slot, &self.waker) {
      (Some(_), Some(waker)) if waker.will_wake(current) => return,
      (Some(slot), _) => self.signal.update(slot, current),
      (None, _) => self.slot = Some(self.signal.register(current)),
    }
    self.waker = Some(current.clone());
  }
}

impl Future for Watch {
  type Output = ();

  fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
    if self.triggered(cx) {
      Poll::Ready(())
    } else {
      Poll::Pending
    }
  }
}

impl Drop for Watch {
  fn drop(&mut self) {
    if let Some(slot) = self.slot.take() {
      self.signal.deregister(slot);
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::sync::atomic::AtomicUsize;
  use std::sync::atomic::Ordering;
  use std::task::Wake;
  use std::task::Waker;

  use super::ShutdownSignal;

  #[derive(Default)]
  struct CountingWaker(AtomicUsize);

  impl Wake for CountingWaker {
    fn wake(self: Arc<Self>) {
      self.0.fetch_add(1, Ordering::SeqCst);
    }
  }

  fn count(waker: &Arc<CountingWaker>) -> usize {
    waker.0.load(Ordering::SeqCst)
  }

  #[test]
  fn trigger_wakes_each_registered_connection_once() {
    let signal = ShutdownSignal::default();
    let (gone, live) = (
      Arc::new(CountingWaker::default()),
      Arc::new(CountingWaker::default()),
    );
    let gone_slot = signal.register(&Waker::from(gone.clone()));
    signal.register(&Waker::from(live.clone()));
    signal.deregister(gone_slot);
    assert!(!signal.is_triggered());
    signal.trigger();
    assert!(signal.is_triggered());
    assert_eq!((count(&gone), count(&live)), (0, 1));
  }

  #[test]
  fn updated_waker_replaces_the_registered_one() {
    let signal = ShutdownSignal::default();
    let (old, new) = (
      Arc::new(CountingWaker::default()),
      Arc::new(CountingWaker::default()),
    );
    let slot = signal.register(&Waker::from(old.clone()));
    signal.update(slot, &Waker::from(new.clone()));
    signal.trigger();
    assert_eq!((count(&old), count(&new)), (0, 1));
  }

  #[test]
  fn freed_slots_are_reused() {
    let signal = ShutdownSignal::default();
    let waker = Waker::from(Arc::new(CountingWaker::default()));
    let first = signal.register(&waker);
    signal.deregister(first);
    assert_eq!(signal.register(&waker), first);
  }
}
