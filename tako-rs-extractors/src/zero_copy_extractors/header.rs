//! Zero-copy single-header extractor.

use http::HeaderValue;
use http::StatusCode;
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

tako_rs_core::head_extractor! {
  impl<'a> AuthorizationBorrowed<'a> {
    type Error = MissingHeader;
    const READY: Ready = Ready::Always;
    |head| match head.headers.get(http::header::AUTHORIZATION) {
      Some(value) => Ok(Self(value)),
      None => Err(MissingHeader("authorization")),
    }
  }
}

pub struct AuthorizationOptBorrowed<'a>(pub Option<&'a HeaderValue>);

tako_rs_core::head_extractor! {
  impl<'a> AuthorizationOptBorrowed<'a> {
    type Error = std::convert::Infallible;
    const READY: Ready = Ready::Always;
    |head| Ok(Self(head.headers.get(http::header::AUTHORIZATION)))
  }
}
