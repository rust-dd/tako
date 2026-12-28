use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use futures_util::future::BoxFuture;
use futures_util::future::Either;

use super::sanitize_response;
use crate::conn_info::ConnInfo;
use crate::handler::HandlerFuture;
use crate::router::Dispatch;
use crate::router::Router;
use crate::types::Request;
use crate::types::Response;

#[allow(
  clippy::redundant_allocation,
  reason = "Each connection needs its own reference count instead of sharing the endpoint counter"
)]
/// Starts one request on a connection's router; multiplexed responses lose hop-by-hop fields.
pub fn respond(
  router: Arc<Arc<Router>>,
  req: Request,
  info: &ConnInfo,
) -> impl Future<Output = Response> + use<> {
  let multiplexed = matches!(req.version(), http::Version::HTTP_2 | http::Version::HTTP_3);
  let pending = match router.begin_with_info(req, Some(info)) {
    Dispatch::Handler(handler) => Either::Left(handler),
    Dispatch::Full(req) => {
      Either::Right(Box::pin(async move { router.dispatch_full(req).await }) as BoxFuture<_>)
    }
  };
  Answer {
    pending,
    multiplexed,
  }
}

pin_project_lite::pin_project! {
  /// The response to one request a connection started.
  struct Answer {
    #[pin]
    pending: Either<HandlerFuture, BoxFuture<'static, Response>>,
    multiplexed: bool,
  }
}

impl Future for Answer {
  type Output = Response;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Response> {
    let this = self.project();
    let response = ready!(this.pending.poll(cx));
    Poll::Ready(if *this.multiplexed {
      sanitize_response(response)
    } else {
      response
    })
  }
}

/// Dispatches a transport request, providing connection metadata to every middleware and
/// to handlers whose extractors need it. Pre-existing request extensions are preserved.
pub async fn dispatch_with_info(router: &Router, req: Request, info: &ConnInfo) -> Response {
  match router.begin_with_info(req, Some(info)) {
    Dispatch::Handler(handler) => handler.await,
    Dispatch::Full(req) => router.dispatch_full(req).await,
  }
}

#[cfg(test)]
mod tests;
