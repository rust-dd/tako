//! Zero-copy single-header extractor.

use http::HeaderValue;
use http::StatusCode;
use http::request::Parts;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::FromRequestParts;
use tako_rs_core::extractors::Ready;
use tako_rs_core::responder::Responder;

/// A required header is absent; responds 400.
#[derive(Debug)]
pub struct MissingHeader(pub &'static str);

impl std::fmt::Display for MissingHeader {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "missing required header: {}", self.0)
  }
}

impl std::error::Error for MissingHeader {}

impl Responder for MissingHeader {
  fn into_response(self) -> tako_rs_core::types::Response {
    tako_rs_core::responder::FrameworkGenerated::mark(
      (StatusCode::BAD_REQUEST, self.to_string()).into_response(),
    )
  }
}

/// The `Authorization` header value; rejects with [`MissingHeader`] when absent.
pub struct AuthorizationBorrowed<'a>(pub &'a HeaderValue);

impl<'a> FromRequest<'a> for AuthorizationBorrowed<'a> {
  type Error = MissingHeader;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut tako_rs_core::types::Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(
      req
        .headers()
        .get(http::header::AUTHORIZATION)
        .map(AuthorizationBorrowed)
        .ok_or(MissingHeader("authorization")),
    )
  }
}

impl<'a> FromRequestParts<'a> for AuthorizationBorrowed<'a> {
  type Error = MissingHeader;
  const READY: Ready = Ready::Always;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(
      parts
        .headers
        .get(http::header::AUTHORIZATION)
        .map(AuthorizationBorrowed)
        .ok_or(MissingHeader("authorization")),
    )
  }
}

pub struct AuthorizationOptBorrowed<'a>(pub Option<&'a HeaderValue>);

impl<'a> FromRequest<'a> for AuthorizationOptBorrowed<'a> {
  type Error = std::convert::Infallible;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut tako_rs_core::types::Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(Ok(AuthorizationOptBorrowed(
      req.headers().get(http::header::AUTHORIZATION),
    )))
  }
}

impl<'a> FromRequestParts<'a> for AuthorizationOptBorrowed<'a> {
  type Error = std::convert::Infallible;
  const READY: Ready = Ready::Always;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(Ok(AuthorizationOptBorrowed(
      parts.headers.get(http::header::AUTHORIZATION),
    )))
  }
}
