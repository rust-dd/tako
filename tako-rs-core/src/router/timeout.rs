//! Request-timeout enforcement for the dispatch pipeline.

use std::future::Future;
use std::future::poll_fn;
use std::pin::pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use http::StatusCode;

use super::Mode;
use super::Router;
use super::dispatch::empty_status_response;
use crate::route::Route;
use crate::rt::Sleep;
use crate::types::Request;
use crate::types::Response;

/// A timer that starts with the first wait, since most answers come on the first poll.
#[derive(Default)]
pub(super) struct Limit(Option<Sleep>);

impl Limit {
  /// Ready once `after` has passed since the first call.
  pub(super) fn poll(&mut self, after: Duration, cx: &mut Context<'_>) -> Poll<()> {
    let sleep = self.0.get_or_insert_with(|| crate::rt::sleep(after));
    sleep.poll_deadline(cx)
  }
}

pub(super) async fn run_with_timeout(
  work: impl Future<Output = Response>,
  timeout_duration: Option<Duration>,
) -> Result<Response, ()> {
  let Some(duration) = timeout_duration else {
    return Ok(work.await);
  };
  let mut work = pin!(work);
  let mut limit = Limit::default();
  poll_fn(|cx| match work.as_mut().poll(cx) {
    Poll::Ready(response) => Poll::Ready(Ok(response)),
    Poll::Pending => limit.poll(duration, cx).map(Err),
  })
  .await
}

impl<M: Mode> Router<M> {
  /// The timeout of a request to `route`, and the router whose timeout answer applies.
  pub(super) fn timeout_of<'a>(
    &'a self,
    route: Option<&'a Route<M>>,
  ) -> (&'a Self, Option<Duration>) {
    let scope = route
      .and_then(|route| route.timeout_scope.as_deref())
      .unwrap_or(self);
    let timeout = route
      .and_then(|route| route.get_timeout().or(route.scoped_timeout))
      .or(self.timeout);
    (scope, timeout)
  }

  /// Whether this router says how a late request is answered.
  pub(super) fn answers_timeouts(&self) -> bool {
    self.timeout_status.is_some() || self.timeout_fallback.is_some()
  }

  /// The answer to a late request without a [`Router::timeout_fallback`].
  pub(super) fn timed_out(&self) -> Response {
    empty_status_response(self.timeout_status.unwrap_or(StatusCode::GATEWAY_TIMEOUT))
  }

  pub(super) fn snapshot_for_timeout(&self, req: &Request) -> Option<Request> {
    self.timeout_fallback.as_ref().map(|_| {
      let mut saved = Request::default();
      *saved.method_mut() = req.method().clone();
      *saved.uri_mut() = req.uri().clone();
      *saved.version_mut() = req.version();
      *saved.headers_mut() = req.headers().clone();
      *saved.extensions_mut() = req.extensions().clone();
      saved
    })
  }

  pub(super) async fn handle_timeout(&self, request: Option<Request>) -> Response {
    if let Some(handler) = &self.timeout_fallback {
      handler.call(request.unwrap_or_default()).await
    } else {
      self.timed_out()
    }
  }
}
