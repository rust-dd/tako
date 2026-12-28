use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use tako_rs_core::rt;

pin_project_lite::pin_project! {
  /// One of many futures in a task, which share its budget. After a poll in which it used that
  /// up, it lets those behind it go first: Tokio wakes it at once, ahead of them.
  pub(crate) struct Fair<F> {
    #[pin]
    future: F,
    yields: bool,
  }
}

impl<F> Fair<F> {
  pub(crate) fn new(future: F) -> Self {
    Self {
      future,
      yields: false,
    }
  }
}

impl<F: Future> Future for Fair<F> {
  type Output = F::Output;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
    let this = self.project();
    if std::mem::take(this.yields) || rt::is_spent() {
      cx.waker().wake_by_ref();
      return Poll::Pending;
    }
    let poll = this.future.poll(cx);
    *this.yields = poll.is_pending() && rt::is_spent();
    poll
  }
}
