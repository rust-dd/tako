//! Request dispatch: route matching and the middleware/timeout pipeline.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use http::Method;
use http::StatusCode;
use http_body::Body;

use super::Chain;
use super::Dispatch;
use super::Guarded;
use super::Mode;
use super::Router;
use super::escapes::canonical_path;
use super::fast_path::clear_route_entries;
use super::fast_path::set_matched_path;
use super::fast_path::set_params;
use crate::body::TakoBody;
use crate::handler::BoxHandler;
use crate::middleware::Next;
use crate::middleware::Started;
use crate::route::Route;
use crate::types::Request;
use crate::types::Response;

#[inline]
pub(crate) fn empty_status_response(status: StatusCode) -> Response {
  let mut resp = crate::responder::new_response(TakoBody::empty());
  *resp.status_mut() = status;
  crate::responder::FrameworkGenerated::mark(resp)
}

/// Whether HTTP lets no body follow a response with `status` to `method`.
pub fn is_bodiless(method: &Method, status: StatusCode) -> bool {
  *method == Method::HEAD
    || status.is_informational()
    || matches!(
      status,
      StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
    )
}

/// Drops the body that no response to a HEAD and no 204, 205 or 304 may have, and the length that
/// a 204 or 205 names. A HEAD gets the length that the body had, if it is known.
#[inline]
pub(crate) fn drop_forbidden(response: &mut Response, head: bool) {
  match response.status() {
    StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT => {
      response.headers_mut().remove(http::header::CONTENT_LENGTH);
    }
    StatusCode::NOT_MODIFIED => {}
    _ if !head => return,
    status => {
      if !status.is_informational()
        && !response
          .headers()
          .contains_key(http::header::TRANSFER_ENCODING)
        && let Some(length) = response.body().size_hint().exact()
      {
        response
          .headers_mut()
          .entry(http::header::CONTENT_LENGTH)
          .or_insert(http::HeaderValue::from(length));
      }
    }
  }
  *response.body_mut() = TakoBody::empty();
}

impl<M: Mode> Router<M> {
  /// `path` as [`Self::route_at`] takes it.
  pub(super) fn lookup_path<'p>(&self, path: &'p str) -> Cow<'p, str> {
    if self.has_escapes {
      canonical_path(path)
    } else {
      Cow::Borrowed(path)
    }
  }

  /// The route for a request; a GET route also answers HEAD.
  #[inline]
  pub(super) fn route_at<'r, 'p>(
    &'r self,
    method: &Method,
    path: &'p str,
  ) -> Option<matchit::Match<'r, 'p, &'r Arc<Route<M>>>> {
    let mut method = method;
    loop {
      if let Some(routes) = self.inner.get(method)
        && let Ok(matched) = routes.at(path)
      {
        return Some(matched);
      }
      if *method != Method::HEAD {
        return None;
      }
      method = &Method::GET;
    }
  }

  /// Starts `endpoint` behind the global middleware.
  pub(crate) fn start_behind_middleware(
    &self,
    req: Request,
    endpoint: BoxHandler<M>,
  ) -> Started<M> {
    if self.has_global_middleware.load(Ordering::Acquire) {
      let next = Next {
        chain: self.global_chain(),
        index: 0,
        endpoint: Some(endpoint),
      };
      next.start(req)
    } else {
      Started::Handler {
        future: endpoint.call(req),
      }
    }
  }

  /// This thread's copy of the global middleware, ending in the fallback.
  pub(super) fn global_chain(&self) -> Arc<Chain<M>> {
    self.per_thread.chain(self.middleware_version.get(), || {
      Chain::new(self.middlewares.load().to_vec(), self.fallback.clone())
    })
  }

  /// This thread's copy of the global and `route`'s middleware, ending in its handler.
  pub(super) fn route_chain(&self, route: &Route<M>) -> Arc<Chain<M>> {
    let versions = (
      self.middleware_version.get(),
      route.middleware_version.get(),
    );
    route.per_thread.chain(versions, || {
      let steps = (self.middlewares.load().iter())
        .chain(route.middlewares.load().iter())
        .cloned()
        .collect();
      Chain::new(steps, Some(route.handler.clone()))
    })
  }

  /// Runs routing, middleware and request signal hooks under one request timeout.
  /// Cancellation drops pending hooks without replaying completion events.
  #[inline]
  pub async fn dispatch(&self, req: Request) -> Response {
    let head = req.method() == Method::HEAD;
    let begun = self.begin(req, None);
    let mut response = self.finish(begun).await;
    drop_forbidden(&mut response, head);
    response
  }

  /// Runs what [`Router::begin`] left to do.
  #[inline]
  pub(crate) async fn finish(&self, begun: Dispatch<M>) -> Response {
    match begun {
      Dispatch::Handler(handler) => handler.await,
      Dispatch::Chain(middleware) => middleware.await,
      // SAFETY: the guard comes from this router.
      Dispatch::Guarded(started, guard) => unsafe { Guarded::new(started, self, guard) }.await,
      Dispatch::Full(req) => self.dispatch_full(req).await,
    }
  }

  /// Runs a request through middleware, timeouts, fallbacks, and error hooks; the response to a
  /// HEAD still has its body.
  pub(crate) async fn dispatch_full(&self, mut req: Request) -> Response {
    #[cfg(feature = "plugins")]
    if self.setup_plugins_once().is_err() {
      return empty_status_response(StatusCode::INTERNAL_SERVER_ERROR);
    }
    if req
      .extensions()
      .get::<crate::router_state::OriginalUriMarker>()
      .is_none()
    {
      let original = crate::router_state::OriginalUriMarker(req.uri().clone());
      req.extensions_mut().insert(original);
    }
    let (mut parts, body) = req.into_parts();
    let route =
      if let Some(matched) = self.route_at(&parts.method, &self.lookup_path(parts.uri.path())) {
        set_params(&mut parts.extensions, matched.value, &matched.params);
        set_matched_path(&mut parts.extensions, matched.value);
        Some(matched.value.as_ref())
      } else {
        clear_route_entries(&mut parts.extensions);
        None
      };
    self.set_route_entries(&mut parts.extensions, route);
    let req = Request::from_parts(parts, body);
    let request_parts = self.error_handler_with_parts.as_ref().map(|_| {
      let mut saved = Request::default();
      *saved.method_mut() = req.method().clone();
      *saved.uri_mut() = req.uri().clone();
      *saved.version_mut() = req.version();
      *saved.headers_mut() = req.headers().clone();
      *saved.extensions_mut() = req.extensions().clone();
      saved.into_parts().0
    });

    #[cfg(feature = "signals")]
    let signals = super::request_signals::RequestSignals::new(&self.signals, route, &req);
    let method = (self.observers.any()).then(|| req.method().clone());
    let path = route.map(|route| &*route.path);
    let observed = (method.as_ref()).map(|method| self.start_observed(method, path));
    let (timeout_router, effective_timeout) = self.timeout_of(route);
    let fallback_request =
      effective_timeout.and_then(|_| timeout_router.snapshot_for_timeout(&req));
    let lifecycle = async {
      #[cfg(feature = "signals")]
      if let Some(signals) = &signals {
        signals.started().await;
      }
      let response = self.start_endpoint(req, route).await;
      let response = self.handle_errors(response, request_parts.as_ref());
      #[cfg(feature = "signals")]
      if let Some(signals) = signals {
        signals.complete(response.status()).await;
      }
      response
    };
    let outcome = super::timeout::run_with_timeout(lifecycle, effective_timeout).await;
    let mut response = if let Ok(response) = outcome {
      response
    } else {
      let response = timeout_router.handle_timeout(fallback_request).await;
      self.handle_errors(response, request_parts.as_ref())
    };
    // Completion signal hooks can still time out, so only here is the client's answer known.
    if let Some(observed) = observed {
      observed.answered(&mut response);
    }
    response
  }

  fn start_endpoint(&self, req: Request, route: Option<&Route<M>>) -> Started<M> {
    let Some(route) = route else {
      return self.start_unmatched(req);
    };
    // Failures still pass through error formatting and completion signals.
    #[cfg(feature = "plugins")]
    if route.setup_plugins_once().is_err() {
      return Started::ready(empty_status_response(StatusCode::INTERNAL_SERVER_ERROR));
    }
    if (route.protocol_guard()).is_some_and(|guard| guard != req.version()) {
      return Started::ready(empty_status_response(
        StatusCode::HTTP_VERSION_NOT_SUPPORTED,
      ));
    }
    if self.runs_middleware(route) {
      Self::start_chain(self.route_chain(route), req)
    } else {
      Started::Handler {
        future: route.handler.call(req),
      }
    }
  }

  fn handle_errors(
    &self,
    response: Response,
    request_parts: Option<&http::request::Parts>,
  ) -> Response {
    let mut response = self.maybe_apply_error_handler(response);
    if (response.status().is_client_error() || response.status().is_server_error())
      && let (Some(handler), Some(parts)) = (&self.error_handler_with_parts, request_parts)
    {
      response = handler(parts, response);
    }
    response
  }

  /// Hands 5xx responses to [`Router::error_handler`], 4xx to [`Router::client_error_handler`].
  pub(super) fn maybe_apply_error_handler(&self, response: Response) -> Response {
    let status = response.status();
    if status.is_server_error() {
      if let Some(handler) = &self.error_handler {
        return handler(response);
      }
    } else if status.is_client_error()
      && let Some(handler) = &self.client_error_handler
    {
      return handler(response);
    }
    response
  }
}
