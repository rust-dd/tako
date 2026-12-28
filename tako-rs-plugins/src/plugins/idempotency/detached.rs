use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use futures_util::future::BoxFuture;
use tako_rs_core::rt::spawn_from_drop;

/// A future that goes on in the background when it is dropped before its end.
pub(super) struct Detached<T: Send + 'static>(Option<BoxFuture<'static, T>>);

impl<T: Send + 'static> Detached<T> {
  pub(super) fn new(future: impl Future<Output = T> + Send + 'static) -> Self {
    Self(Some(Box::pin(future)))
  }
}

impl<T: Send + 'static> Future for Detached<T> {
  type Output = T;

  fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
    let future = self.0.as_mut().expect("not polled after its end");
    let output = ready!(future.as_mut().poll(cx));
    self.0 = None;
    Poll::Ready(output)
  }
}

impl<T: Send + 'static> Drop for Detached<T> {
  fn drop(&mut self) {
    if let Some(future) = self.0.take() {
      spawn_from_drop(async {
        future.await;
      });
    }
  }
}
