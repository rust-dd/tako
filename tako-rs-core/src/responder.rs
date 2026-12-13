//! The [`Responder`] trait, which turns handler return values into responses.
//!
//! # Examples
//!
//! ```rust
//! use tako::responder::Responder;
//! use http::StatusCode;
//!
//! // String response
//! let response = "Hello, World!".into_response();
//!
//! // Status code with body
//! let response = (StatusCode::OK, "Success").into_response();
//!
//! // Empty response
//! let response = ().into_response();
//! ```

use std::borrow::Cow;
use std::convert::Infallible;

use bytes::Bytes;
use http::HeaderMap;
use http::StatusCode;
use http::header::HeaderName;
use http::header::HeaderValue;
use http_body_util::Full;

use crate::body::TakoBody;
use crate::types::Response;

/// Plain-text 404 response, e.g. for `router.fallback(|_| async { NOT_FOUND })`.
pub const NOT_FOUND: (StatusCode, &str) = (StatusCode::NOT_FOUND, "Not Found");

/// Converts a handler's return value into a response.
///
/// # Examples
///
/// ```rust
/// use tako::responder::Responder;
/// use tako::body::TakoBody;
/// use http::Response;
///
/// // Custom implementation
/// struct JsonResponse {
///     data: String,
/// }
///
/// impl Responder for JsonResponse {
///     fn into_response(self) -> Response<TakoBody> {
///         let mut response = Response::new(TakoBody::from(self.data));
///         response.headers_mut().insert(
///             "content-type",
///             "application/json".parse().unwrap()
///         );
///         response
///     }
/// }
/// ```
#[doc(alias = "response")]
pub trait Responder {
  fn into_response(self) -> Response;
}

impl Responder for Response {
  fn into_response(self) -> Response {
    self
  }
}

impl Responder for TakoBody {
  fn into_response(self) -> Response {
    new_response(self)
  }
}

impl Responder for &'static str {
  fn into_response(self) -> Response {
    content_response(
      TakoBody::from(Bytes::from_static(self.as_bytes())),
      "text/plain; charset=utf-8",
    )
  }
}

impl Responder for String {
  fn into_response(self) -> Response {
    content_response(TakoBody::from(self), "text/plain; charset=utf-8")
  }
}

impl Responder for () {
  fn into_response(self) -> Response {
    new_response(TakoBody::empty())
  }
}

impl Responder for Infallible {
  fn into_response(self) -> Response {
    match self {}
  }
}

impl<R: Responder> Responder for (StatusCode, R) {
  fn into_response(self) -> Response {
    let mut response = self.1.into_response();
    *response.status_mut() = self.0;
    response
  }
}

impl Responder for Bytes {
  fn into_response(self) -> Response {
    content_response(TakoBody::from(self), "application/octet-stream")
  }
}

impl Responder for Vec<u8> {
  fn into_response(self) -> Response {
    Bytes::from(self).into_response()
  }
}

impl Responder for Cow<'static, str> {
  fn into_response(self) -> Response {
    match self {
      Cow::Borrowed(s) => s.into_response(),
      Cow::Owned(s) => s.into_response(),
    }
  }
}

impl Responder for serde_json::Value {
  fn into_response(self) -> Response {
    match serde_json::to_vec(&self) {
      Ok(buf) => {
        let mut res = new_response(TakoBody::full(Full::from(Bytes::from(buf))));
        res.headers_mut().insert(
          http::header::CONTENT_TYPE,
          HeaderValue::from_static(mime::APPLICATION_JSON.as_ref()),
        );
        res
      }
      Err(err) => {
        let mut res = Response::new(TakoBody::from(err.to_string()));
        *res.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        res.headers_mut().insert(
          http::header::CONTENT_TYPE,
          HeaderValue::from_static(mime::TEXT_PLAIN_UTF_8.as_ref()),
        );
        res
      }
    }
  }
}

/// Headers replace any the inner responder set under the same name.
impl<R: Responder> Responder for (HeaderMap, R) {
  fn into_response(self) -> Response {
    let mut response = self.1.into_response();
    if response.headers().is_empty() {
      crate::recycle::recycle_headers(std::mem::replace(response.headers_mut(), self.0));
    } else {
      response.headers_mut().extend(self.0);
    }
    response
  }
}

/// Headers replace any the inner responder set under the same name; repeated names append.
impl<R: Responder, const N: usize> Responder for ([(HeaderName, HeaderValue); N], R) {
  fn into_response(self) -> Response {
    let mut response = self.1.into_response();
    let headers = response.headers_mut();
    for (name, _) in &self.0 {
      headers.remove(name);
    }
    for (name, value) in self.0 {
      headers.append(name, value);
    }
    response
  }
}

impl<R: Responder> Responder for (StatusCode, HeaderMap, R) {
  fn into_response(self) -> Response {
    let (status, headers, inner) = self;
    (status, (headers, inner)).into_response()
  }
}

impl<R: Responder, const N: usize> Responder for (StatusCode, [(HeaderName, HeaderValue); N], R) {
  fn into_response(self) -> Response {
    let (status, headers, inner) = self;
    (status, (headers, inner)).into_response()
  }
}

impl Responder for HeaderMap {
  fn into_response(self) -> Response {
    let mut res = Response::new(TakoBody::empty());
    *res.headers_mut() = self;
    res
  }
}

impl Responder for StatusCode {
  fn into_response(self) -> Response {
    let mut res = new_response(TakoBody::empty());
    *res.status_mut() = self;
    res
  }
}

/// Response extension on responses tako builds itself rather than a handler or middleware:
/// router 404, 405, 505 and timeout answers, and built-in extractor rejections.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FrameworkGenerated;

impl FrameworkGenerated {
  /// Adds the marker to `response`.
  pub fn mark(mut response: Response) -> Response {
    response.extensions_mut().insert(Self);
    response
  }

  /// Whether `response` carries the marker.
  pub fn is_marked(response: &Response) -> bool {
    response.extensions().get::<Self>().is_some()
  }
}

pub struct StaticHeaders<const N: usize>(pub [(HeaderName, &'static str); N]);

impl<const N: usize> Responder for StaticHeaders<N> {
  fn into_response(self) -> Response {
    let mut response = ().into_response();
    for (name, value) in self.0 {
      response
        .headers_mut()
        .append(name, HeaderValue::from_static(value));
    }
    response
  }
}

impl Responder for anyhow::Error {
  fn into_response(self) -> Response {
    tracing::error!(error = ?self, "request handler failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
  }
}

/// Converts either branch through its own [`Responder`] implementation.
impl<T: Responder, E: Responder> Responder for Result<T, E> {
  fn into_response(self) -> Response {
    match self {
      Ok(value) => value.into_response(),
      Err(error) => error.into_response(),
    }
  }
}

/// Builds a response on a header map recycled from an earlier request.
pub(crate) fn new_response(body: TakoBody) -> Response {
  let mut response = Response::new(body);
  *response.headers_mut() = crate::recycle::take_headers();
  response
}

fn content_response(body: TakoBody, content_type: &'static str) -> Response {
  let mut response = new_response(body);
  response.headers_mut().insert(
    http::header::CONTENT_TYPE,
    HeaderValue::from_static(content_type),
  );
  response
}
