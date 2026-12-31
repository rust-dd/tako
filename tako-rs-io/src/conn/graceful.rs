use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use pin_project_lite::pin_project;

use super::ShutdownSignal;
use super::Stage;
use super::shutdown::Watch;

pin_project! {
  /// Runs a connection and tells it each [`Stage`] of a shutdown; it registers its task once
  /// instead of polling a shared lock on every wake.
  pub struct Graceful<C, G> {
    #[pin]
    conn: C,
    graceful: G,
    stage: Stage,
    watch: Watch,
  }
}

impl<C, G> Graceful<C, G>
where
  C: Future,
  G: FnMut(Pin<&mut C>, Stage),
{
  pub fn new(conn: C, graceful: G, signal: Arc<ShutdownSignal>) -> Self {
    Self {
      conn,
      graceful,
      stage: Stage::Serving,
      watch: Watch::new(signal),
    }
  }
}

impl<C, G> Future for Graceful<C, G>
where
  C: Future,
  G: FnMut(Pin<&mut C>, Stage),
{
  type Output = C::Output;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let mut this = self.project();
    let stage = this.watch.stage(cx);
    if stage != *this.stage {
      *this.stage = stage;
      (this.graceful)(this.conn.as_mut(), stage);
    }
    this.conn.poll(cx)
  }
}
