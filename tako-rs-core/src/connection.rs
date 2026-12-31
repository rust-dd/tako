//! Hands the requests of a connection to a router.

use std::borrow::Borrow;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use http::Method;
use tako_rs_io::conn::sanitize_response;

use self::tunnel::Tunnel;
use crate::conn_info::ConnInfo;
use crate::middleware::Started;
pub use crate::recycle::annotate;
use crate::router::Dispatch;
use crate::router::Guarded;
use crate::router::Mode;
use crate::router::Router;
use crate::router::drop_forbidden;
pub use crate::router::is_bodiless;
use crate::types::Request;
use crate::types::Response;

#[cfg(test)]
mod tests;
mod tunnel;

#[allow(
  clippy::redundant_allocation,
  reason = "Each connection needs its own reference count instead of sharing the endpoint counter"
)]
/// Starts one request on a connection's router; multiplexed responses lose hop-by-hop fields and
/// a body that they must not have, which HTTP/1.1 leaves out itself.
/// Pass the router by reference: only a request that needs it later clones it.
pub fn respond<M: Mode, R: Borrow<Arc<Arc<Router<M>>>>>(
  router: R,
  mut req: Request,
  info: &ConnInfo,
) -> Answer<M> {
  let router = router.borrow();
  let head = req.method() == Method::HEAD;
  let multiplexed = matches!(req.version(), http::Version::HTTP_2 | http::Version::HTTP_3);
  let tunnel = if multiplexed && *req.method() == Method::CONNECT {
    Tunnel::open(&mut req)
  } else {
    None
  };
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
    head,
    multiplexed,
    tunnel,
  }
}

pin_project_lite::pin_project! {
  /// The response to one request a connection started.
  pub struct Answer<M: Mode> {
    #[pin]
    pending: Pending<M>,
    head: bool,
    multiplexed: bool,
    tunnel: Option<Box<Tunnel>>,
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
    let mut response = ready!(match this.pending.project() {
      PendingProj::Started { started } => started.poll(cx),
      PendingProj::Guarded { guarded } => guarded.poll(cx),
    });
    if *this.multiplexed {
      drop_forbidden(&mut response, *this.head);
      response = sanitize_response(response);
      if let Some(tunnel) = this.tunnel.take() {
        response = tunnel.answer(response);
      }
    }
    Poll::Ready(response)
  }
}

/// Dispatches a transport request, providing connection metadata to every middleware and
/// to handlers whose extractors need it. Pre-existing request extensions are preserved.
pub async fn dispatch_with_info<M: Mode>(
  router: &Router<M>,
  req: Request,
  info: &ConnInfo,
) -> Response {
  let head = req.method() == Method::HEAD;
  let begun = router.begin_with_info(req, Some(info));
  let mut response = router.finish(begun).await;
  drop_forbidden(&mut response, head);
  response
}

/// Gives one connection its own handle to the router, so per-request clones bump this count
/// instead of the router's, whose cache line every worker thread would contend on.
#[must_use]
pub fn connection_router<M: Mode>(router: &Arc<Router<M>>) -> Arc<Arc<Router<M>>> {
  Arc::new(Arc::clone(router))
}
