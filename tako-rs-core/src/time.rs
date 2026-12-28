//! Timers on whichever runtime the caller runs. With compio they are `!Send`, like compio's
//! own, since a compio task and what it owns stay on one thread.

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

pub use crate::rt::Elapsed;
pub use crate::rt::now;

#[cfg(feature = "compio")]
type Local = PhantomData<*const ()>;
#[cfg(not(feature = "compio"))]
type Local = PhantomData<()>;

/// Resolves once its deadline passes.
pub struct Sleep {
  inner: crate::rt::Sleep,
  _local: Local,
}

#[must_use]
pub fn sleep(duration: Duration) -> Sleep {
  Sleep {
    inner: crate::rt::sleep(duration),
    _local: PhantomData,
  }
}

#[must_use]
pub fn sleep_until(deadline: Instant) -> Sleep {
  Sleep {
    inner: crate::rt::sleep_until(deadline),
    _local: PhantomData,
  }
}

impl Sleep {
  pub fn reset(&mut self, deadline: Instant) {
    self.inner.reset(deadline);
  }
}

impl Future for Sleep {
  type Output = ();

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
    Pin::new(&mut self.get_mut().inner).poll(cx)
  }
}

pin_project_lite::pin_project! {
  /// The output of the future, or [`Elapsed`] when the duration passes first.
  pub struct Timeout<F> {
    #[pin]
    inner: crate::rt::Timeout<F>,
    _local: Local,
  }
}

pub fn timeout<F: Future>(duration: Duration, future: F) -> Timeout<F> {
  Timeout {
    inner: crate::rt::timeout(duration, future),
    _local: PhantomData,
  }
}

impl<F: Future> Future for Timeout<F> {
  type Output = Result<F::Output, Elapsed>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    self.project().inner.poll(cx)
  }
}
