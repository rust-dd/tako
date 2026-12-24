//! Handlers run inside a driver, which serves every connection on its socket: a handler's panic
//! is caught and logged once, and ends only that handler's request or session.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

/// A handler panicked; the panic was logged.
pub(crate) struct Panicked;

/// Runs `f`, catching a panic, which is logged as `what`'s.
pub(crate) fn catch<T>(what: &str, f: impl FnOnce() -> T) -> Result<T, Panicked> {
  std::panic::catch_unwind(AssertUnwindSafe(f)).map_err(|_| {
    tracing::error!("{what} panicked");
    Panicked
  })
}

/// Polls `future`, catching a panic; after `Err` it must not be polled again.
pub(crate) fn poll<F: Future + ?Sized>(
  what: &str,
  future: Pin<&mut F>,
  cx: &mut Context<'_>,
) -> Poll<Result<F::Output, Panicked>> {
  match catch(what, || future.poll(cx)) {
    Ok(poll) => poll.map(Ok),
    Err(panicked) => Poll::Ready(Err(panicked)),
  }
}

/// Runs the future `make` returns; it is made on the first poll, so a panic there is caught too.
pub(crate) async fn run<F: Future<Output = ()>>(what: &'static str, make: impl FnOnce() -> F) {
  let mut future = std::pin::pin!(async move { make().await });
  let _ = std::future::poll_fn(|cx| poll(what, future.as_mut(), cx)).await;
}
