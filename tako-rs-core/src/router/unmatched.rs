//! Requests no route matches: the trailing-slash redirect, 405 and 404, or the fallback.

use std::sync::atomic::Ordering;

use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::header::ALLOW;
use http::header::LOCATION;
use smallvec::SmallVec;

use super::Dispatch;
use super::Mode;
use super::Router;
use super::dispatch::empty_status_response;
use crate::handler::BoxHandler;
use crate::handler::HandlerFuture;
use crate::middleware::Started;
use crate::types::Request;
use crate::types::Response;

/// The router's own answer to a request no route matches.
#[derive(Clone)]
struct Miss {
  status: StatusCode,
  field: Option<(HeaderName, HeaderValue)>,
}

impl Miss {
  fn response(&self) -> Response {
    let mut response = empty_status_response(self.status);
    if let Some((name, value)) = &self.field {
      response.headers_mut().insert(name.clone(), value.clone());
    }
    response
  }
}

impl<M: Mode> Router<M> {
  /// Answers a request without a route; `None` when middleware, a fallback or a signal
  /// listener has to see it.
  #[inline(never)]
  pub(super) fn begin_unmatched(&self, req: &Request) -> Option<Dispatch<M>> {
    #[cfg(feature = "signals")]
    if super::request_signals::listening(&self.signals, None::<&crate::route::Route<M>>) {
      return None;
    }
    if self.has_global_middleware.load(Ordering::Acquire) || self.fallback.is_some() {
      return None;
    }
    let observed = (self.observers.any()).then(|| self.start_observed(req.method(), None));
    let miss = self.miss(req.method(), req.uri());
    let mut response = self.maybe_apply_error_handler(miss.response());
    if let Some(observed) = observed {
      observed.answered(&mut response);
    }
    Some(Dispatch::Chain(Started::ready(response)))
  }

  /// Starts a request without a route, behind the global middleware.
  pub(super) fn start_unmatched(&self, req: Request) -> Started<M> {
    let miss = self.miss(req.method(), req.uri());
    let fallback = (self.fallback.as_ref()).filter(|_| miss.status == StatusCode::NOT_FOUND);
    let has_middleware = self.has_global_middleware.load(Ordering::Acquire);
    match fallback {
      // The global chain ends in the fallback.
      Some(_) if has_middleware => Self::start_chain(self.global_chain(), req),
      Some(handler) => Started::Handler {
        future: handler.call(req),
      },
      None if has_middleware => {
        let endpoint = move |_| HandlerFuture::sendable(std::future::ready(miss.response()));
        self.start_behind_middleware(req, BoxHandler::answering(endpoint))
      }
      None => Started::ready(miss.response()),
    }
  }

  fn miss(&self, method: &Method, uri: &http::Uri) -> Miss {
    let path = &*self.lookup_path(uri.path());
    let other = match path.strip_suffix('/') {
      Some(_) => path.trim_end_matches('/').to_owned(),
      None => format!("{path}/"),
    };
    let redirects = |method: &Method| {
      let matched = (self.inner.get(method)).and_then(|router| router.at(&other).ok());
      matched.map(|matched| matched.value.tsr)
    };
    let is_head = *method == Method::HEAD;
    let redirect = redirects(method).or_else(|| is_head.then(|| redirects(&Method::GET))?);
    if redirect == Some(true) {
      let location = match uri.query() {
        Some(query) => format!("{other}?{query}"),
        None => other,
      };
      return match HeaderValue::try_from(location) {
        Ok(location) => Miss {
          status: StatusCode::TEMPORARY_REDIRECT,
          field: Some((LOCATION, location)),
        },
        Err(_) => Miss {
          status: StatusCode::BAD_REQUEST,
          field: None,
        },
      };
    }
    // RFC 9110: a path routed only for other methods gets 405 with `Allow`, not 404.
    let allowed = self.collect_allowed_methods(path);
    if allowed.is_empty() {
      return Miss {
        status: StatusCode::NOT_FOUND,
        field: None,
      };
    }
    Miss {
      status: StatusCode::METHOD_NOT_ALLOWED,
      // Method tokens are always valid header bytes; this only avoids a panic path.
      field: (HeaderValue::try_from(join_methods(&allowed)).ok()).map(|allow| (ALLOW, allow)),
    }
  }

  /// Methods with a route for `path`, plus HEAD wherever GET is routed.
  fn collect_allowed_methods(&self, path: &str) -> SmallVec<[Method; 4]> {
    let mut allowed = SmallVec::<[Method; 4]>::new();
    for (method, m) in self.inner.iter() {
      if m.at(path).is_ok() {
        allowed.push(method);
      }
    }
    if allowed.contains(&Method::GET) && !allowed.contains(&Method::HEAD) {
      allowed.push(Method::HEAD);
    }
    allowed
  }
}

fn join_methods(methods: &[Method]) -> String {
  let mut out = String::with_capacity(methods.len() * 8);
  for (i, m) in methods.iter().enumerate() {
    if i > 0 {
      out.push_str(", ");
    }
    out.push_str(m.as_str());
  }
  out
}
