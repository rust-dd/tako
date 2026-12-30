//! How an accept loop ends.

use std::future::Future;
use std::pin::pin;
use std::time::Duration;
use std::time::Instant;

use futures_util::future::Either;
use futures_util::future::select;
use tako_rs_core::rt;
use tako_rs_core::server_support::Stage;

/// How long the queue of a listener that stops must stay empty, and how long emptying it may take
/// while more clients connect.
const QUIET: Duration = Duration::from_millis(5);
const QUEUE: Duration = Duration::from_millis(50);

/// The stop signal of an accept loop. The clients that the kernel has queued by then are connected
/// already, and closing the listener would reset them, so they are still accepted.
pub(crate) struct Stop<S> {
  signal: S,
  /// When the shutdown has begun and by when it must be over.
  shutdown: Option<(Instant, Instant)>,
}

impl<S: Future<Output = Instant> + Unpin> Stop<S> {
  /// `signal` resolves once the server stops, with the time by which that must be over.
  pub(crate) fn new(signal: S) -> Self {
    Self {
      signal,
      shutdown: None,
    }
  }

  /// What `future` returns, or `None` once the server stops and it does not resolve at once.
  pub(crate) async fn or<F: Future>(&mut self, future: F) -> Option<F::Output> {
    let mut future = pin!(future);
    let begun = match self.shutdown {
      Some((begun, _)) => begun,
      None => match select(&mut self.signal, future.as_mut()).await {
        Either::Left((deadline, _)) => self.shutdown.insert((Instant::now(), deadline)).0,
        Either::Right((output, _)) => return Some(output),
      },
    };
    if begun.elapsed() >= QUEUE {
      return None;
    }
    // The same future goes on: a dropped completion-based accept can close a taken connection.
    rt::timeout(QUIET, future).await.ok()
  }

  /// Waits until `connections` ended, while `enter` takes them through the stages of the shutdown.
  pub(crate) async fn drain(&self, connections: impl Future<Output = ()>, enter: impl Fn(Stage)) {
    let mut connections = pin!(connections);
    let left = |(_, deadline): (_, Instant)| deadline.saturating_duration_since(Instant::now());
    for (stage, grace) in Stage::graces(self.shutdown.map(left).unwrap_or_default()) {
      enter(stage);
      if rt::timeout(grace, connections.as_mut()).await.is_ok() {
        return;
      }
    }
    enter(Stage::Closing);
    connections.await;
  }
}
