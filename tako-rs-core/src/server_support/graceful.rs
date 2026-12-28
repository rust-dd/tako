use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use pin_project_lite::pin_project;

use super::ShutdownSignal;

pin_project! {
  /// Runs a connection, shut down gracefully once [`ShutdownSignal`] triggers; it registers its
  /// task once instead of polling a shared lock on every wake.
  pub struct Graceful<C, G> {
    #[pin]
    conn: C,
    graceful: Option<G>,
    watch: Watch,
  }
}

impl<C, G> Graceful<C, G>
where
  C: Future,
  G: FnOnce(Pin<&mut C>),
{
  pub fn new(conn: C, graceful: G, signal: Arc<ShutdownSignal>) -> Self {
    Self {
      conn,
      graceful: Some(graceful),
      watch: Watch {
        signal,
        slot: None,
        waker: None,
      },
    }
  }
}

impl<C, G> Future for Graceful<C, G>
where
  C: Future,
  G: FnOnce(Pin<&mut C>),
{
  type Output = C::Output;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let mut this = self.project();
    this.watch.observe(cx);
    if this.watch.signal.is_triggered()
      && let Some(graceful) = this.graceful.take()
    {
      graceful(this.conn.as_mut());
    }
    this.conn.poll(cx)
  }
}

struct Watch {
  signal: Arc<ShutdownSignal>,
  slot: Option<usize>,
  waker: Option<Waker>,
}

impl Watch {
  /// Keeps the current task registered.
  fn observe(&mut self, cx: &Context<'_>) {
    let current = cx.waker();
    match (self.slot, &self.waker) {
      (Some(_), Some(waker)) if waker.will_wake(current) => return,
      (Some(slot), _) => self.signal.update(slot, current),
      (None, _) => self.slot = Some(self.signal.register(current)),
    }
    self.waker = Some(current.clone());
  }
}

impl Drop for Watch {
  fn drop(&mut self) {
    if let Some(slot) = self.slot.take() {
      self.signal.deregister(slot);
    }
  }
}
