use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use http_body::Body;
use http_body::Frame;
use http_body::SizeHint;
use tokio::runtime::Handle;

/// Polls and drops `work` inside a Tokio runtime, which its tasks and timers then belong to,
/// from a thread that runs none or another one.
pub(super) struct Within<T> {
  work: Option<T>,
  runtime: Handle,
}

impl<T> Within<T> {
  pub(super) fn new(work: T, runtime: Handle) -> Self {
    Self {
      work: Some(work),
      runtime,
    }
  }
}

impl<F: Future + Unpin> Future for Within<F> {
  type Output = F::Output;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
    let this = self.get_mut();
    let _entered = this.runtime.enter();
    let work = this.work.as_mut().expect("only a drop takes the work");
    Pin::new(work).poll(cx)
  }
}

impl<B: Body + Unpin> Body for Within<B> {
  type Data = B::Data;
  type Error = B::Error;

  fn poll_frame(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Option<Result<Frame<B::Data>, B::Error>>> {
    let this = self.get_mut();
    let _entered = this.runtime.enter();
    let work = this.work.as_mut().expect("only a drop takes the work");
    Pin::new(work).poll_frame(cx)
  }

  fn is_end_stream(&self) -> bool {
    self.work.as_ref().is_none_or(Body::is_end_stream)
  }

  fn size_hint(&self) -> SizeHint {
    self.work.as_ref().map(Body::size_hint).unwrap_or_default()
  }
}

impl<T> Drop for Within<T> {
  fn drop(&mut self) {
    let _entered = self.runtime.enter();
    drop(self.work.take());
  }
}

/// The process's runtime for tools, on a thread that runs Compio instead of Tokio.
pub(super) fn shared_runtime() -> Option<Handle> {
  #[cfg(feature = "compio")]
  if crate::rt::on_compio() {
    use std::sync::LazyLock;

    static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
      tokio::runtime::Builder::new_multi_thread()
        .thread_name("tako-mcp")
        .enable_all()
        .build()
        .expect("the runtime for MCP tools starts")
    });
    return Some(RUNTIME.handle().clone());
  }
  None
}
