//! Timers and spawning on whichever runtime the calling thread runs, so the code that needs
//! them carries no runtime feature branches of its own.

use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

/// The duration passed before the work finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Elapsed;

#[cfg(feature = "compio")]
fn on_compio() -> bool {
  compio::runtime::Runtime::try_with_current(|_| ()).is_ok()
}

/// Runs `future` to completion in the background.
pub(crate) fn spawn(future: impl Future<Output = ()> + Send + 'static) {
  #[cfg(feature = "compio")]
  if on_compio() {
    compio::runtime::spawn(future).detach();
    return;
  }
  tokio::spawn(future);
}

/// A timer on the caller's runtime. Compio's timer is `!Send`, but it only ever runs on the
/// thread that made it, so this wrapper is `Send` for code that must be.
pub(crate) struct Sleep(Inner);

enum Inner {
  Tokio(Pin<Box<tokio::time::Sleep>>),
  #[cfg(feature = "compio")]
  Compio(send_wrapper::SendWrapper<Pin<Box<dyn Future<Output = ()>>>>),
}

pub(crate) fn sleep(duration: Duration) -> Sleep {
  #[cfg(feature = "compio")]
  if on_compio() {
    let sleep: Pin<Box<dyn Future<Output = ()>>> = Box::pin(compio::time::sleep(duration));
    return Sleep(Inner::Compio(send_wrapper::SendWrapper::new(sleep)));
  }
  Sleep(Inner::Tokio(Box::pin(tokio::time::sleep(duration))))
}

pub(crate) fn sleep_until(deadline: Instant) -> Sleep {
  #[cfg(feature = "compio")]
  if on_compio() {
    let sleep: Pin<Box<dyn Future<Output = ()>>> = Box::pin(compio::time::sleep_until(deadline));
    return Sleep(Inner::Compio(send_wrapper::SendWrapper::new(sleep)));
  }
  Sleep(Inner::Tokio(Box::pin(tokio::time::sleep_until(
    deadline.into(),
  ))))
}

impl Future for Sleep {
  type Output = ();

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
    match &mut self.get_mut().0 {
      Inner::Tokio(sleep) => sleep.as_mut().poll(cx),
      #[cfg(feature = "compio")]
      Inner::Compio(sleep) => sleep.as_mut().poll(cx),
    }
  }
}

pin_project_lite::pin_project! {
  /// The output of `future`, or [`Elapsed`] when `duration` passes first.
  pub(crate) struct Timeout<F> {
    #[pin]
    future: F,
    sleep: Sleep,
  }
}

/// A plain future rather than an `async fn`, which would hold `future` twice.
pub(crate) fn timeout<F: Future>(duration: Duration, future: F) -> Timeout<F> {
  Timeout {
    future,
    sleep: sleep(duration),
  }
}

impl<F: Future> Future for Timeout<F> {
  type Output = Result<F::Output, Elapsed>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.project();
    if let Poll::Ready(output) = this.future.poll(cx) {
      return Poll::Ready(Ok(output));
    }
    Pin::new(this.sleep).poll(cx).map(|()| Err(Elapsed))
  }
}
