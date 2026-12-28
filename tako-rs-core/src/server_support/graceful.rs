use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use pin_project_lite::pin_project;

use super::ShutdownSignal;
use super::shutdown::Watch;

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
      watch: Watch::new(signal),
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
    if this.watch.triggered(cx)
      && let Some(graceful) = this.graceful.take()
    {
      graceful(this.conn.as_mut());
    }
    this.conn.poll(cx)
  }
}
