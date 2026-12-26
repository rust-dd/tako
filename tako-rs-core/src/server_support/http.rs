use std::borrow::Borrow;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use super::sanitize_response;
use crate::conn_info::ConnInfo;
use crate::middleware::Started;
use crate::router::Dispatch;
use crate::router::Guarded;
use crate::router::Mode;
use crate::router::Router;
use crate::types::Request;
use crate::types::Response;

#[allow(
  clippy::redundant_allocation,
  reason = "Each connection needs its own reference count instead of sharing the endpoint counter"
)]
/// Starts one request on a connection's router; multiplexed responses lose hop-by-hop fields.
/// Pass the router by reference: only a request that needs it later clones it.
pub fn respond<M: Mode, R: Borrow<Arc<Arc<Router<M>>>>>(
  router: R,
  req: Request,
  info: &ConnInfo,
) -> Answer<M> {
  let router = router.borrow();
  let multiplexed = matches!(req.version(), http::Version::HTTP_2 | http::Version::HTTP_3);
  let pending = match router.begin_with_info(req, Some(info)) {
    Dispatch::Handler(future) => Pending::Started {
      started: Started::Handler { future },
    },
    Dispatch::Chain(started) => Pending::Started { started },
    Dispatch::Guarded(started, guard) => Pending::Guarded {
      // SAFETY: the guard comes from this router.
      guarded: unsafe { Guarded::new(started, Arc::clone(router), guard) },
    },
    Dispatch::Full(req) => Pending::Started {
      started: Started::Boxed {
        future: M::dispatch_boxed(Arc::clone(router), req),
      },
    },
  };
  Answer::<M> {
    pending,
    multiplexed,
  }
}

pin_project_lite::pin_project! {
  /// The response to one request a connection started.
  pub struct Answer<M: Mode> {
    #[pin]
    pending: Pending<M>,
    multiplexed: bool,
  }
}

pin_project_lite::pin_project! {
  #[project = PendingProj]
  enum Pending<M: Mode> {
    Started { #[pin] started: Started<M> },
    Guarded { #[pin] guarded: Guarded<M, Arc<Arc<Router<M>>>> },
  }
}

impl<M: Mode> Future for Answer<M> {
  type Output = Response;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Response> {
    let this = self.project();
    let response = ready!(match this.pending.project() {
      PendingProj::Started { started } => started.poll(cx),
      PendingProj::Guarded { guarded } => guarded.poll(cx),
    });
    Poll::Ready(if *this.multiplexed {
      sanitize_response(response)
    } else {
      response
    })
  }
}

/// Dispatches a transport request, providing connection metadata to every middleware and
/// to handlers whose extractors need it. Pre-existing request extensions are preserved.
pub async fn dispatch_with_info<M: Mode>(
  router: &Router<M>,
  req: Request,
  info: &ConnInfo,
) -> Response {
  match router.begin_with_info(req, Some(info)) {
    Dispatch::Handler(handler) => handler.await,
    Dispatch::Chain(middleware) => middleware.await,
    // SAFETY: the guard comes from this router.
    Dispatch::Guarded(started, guard) => unsafe { Guarded::new(started, router, guard) }.await,
    Dispatch::Full(req) => router.dispatch_full(req).await,
  }
}

#[cfg(test)]
mod tests;
