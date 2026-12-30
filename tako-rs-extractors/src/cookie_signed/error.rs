use http::StatusCode;
use tako_rs_core::responder::Responder;

/// Rejection of [`CookieSigned`](crate::cookie_signed::CookieSigned).
#[derive(Debug)]
#[non_exhaustive]
pub enum CookieSignedError {
  /// Neither a `KeyRing` nor a `Key` is in the request extensions; responds 500.
  MissingKey,
}

impl CookieSignedError {
  fn message(&self) -> &'static str {
    match self {
      Self::MissingKey => "Signed cookie master key not found in request extensions",
    }
  }
}

impl std::fmt::Display for CookieSignedError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(self.message())
  }
}

impl std::error::Error for CookieSignedError {}

impl Responder for CookieSignedError {
  fn into_response(self) -> tako_rs_core::types::Response {
    tako_rs_core::responder::FrameworkGenerated::mark(
      (StatusCode::INTERNAL_SERVER_ERROR, self.message()).into_response(),
    )
  }
}
