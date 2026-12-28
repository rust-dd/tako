//! Handlers and exporters of an arbiter. They can be removed, and a panic in one stays there.

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;

use super::arbiter::Inner;
use super::signal::Signal;

/// Shared by the arbiters that it was merged into.
pub(super) struct Listener<F: ?Sized> {
  removed: Arc<AtomicBool>,
  call: F,
}

pub(super) type Handler = Listener<dyn Fn(Signal) -> BoxFuture<'static, ()> + Send + Sync>;
pub(super) type Exporter = Listener<dyn Fn(&Signal) + Send + Sync>;

impl<F> Listener<F> {
  pub(super) fn new(arbiter: &Arc<Inner>, call: F) -> (Arc<Self>, Registration) {
    let removed = Arc::<AtomicBool>::default();
    let registration = Registration {
      arbiter: Arc::downgrade(arbiter),
      removed: removed.clone(),
    };
    (Arc::new(Self { removed, call }), registration)
  }
}

impl<F: ?Sized> Listener<F> {
  pub(super) fn is_removed(&self) -> bool {
    self.removed.load(Ordering::Acquire)
  }
}

impl Handler {
  pub(super) async fn run(&self, signal: Signal) {
    if self.is_removed() {
      return;
    }
    let id = signal.id.clone();
    let ran = AssertUnwindSafe(async { (self.call)(signal).await }).catch_unwind();
    if ran.await.is_err() {
      tracing::error!("a handler of the signal '{id}' panicked");
    }
  }
}

impl Exporter {
  pub(super) fn run(&self, signal: &Signal) {
    if self.is_removed() {
      return;
    }
    if catch_unwind(AssertUnwindSafe(|| (self.call)(signal))).is_err() {
      tracing::error!("a signal exporter panicked on '{}'", signal.id);
    }
  }
}

/// A handler or exporter on a [`SignalArbiter`](super::SignalArbiter), where it stays if this is
/// dropped.
#[derive(Clone, Debug)]
pub struct Registration {
  arbiter: Weak<Inner>,
  removed: Arc<AtomicBool>,
}

impl Registration {
  /// Takes it off the arbiter and off those that it was merged into. Calls that run go on.
  pub fn remove(&self) {
    self.removed.store(true, Ordering::Release);
    if let Some(arbiter) = self.arbiter.upgrade() {
      arbiter.sweep();
    }
  }
}
