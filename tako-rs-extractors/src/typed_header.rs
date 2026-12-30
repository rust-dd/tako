//! `TypedHeader<H>`: one header decoded through `headers::Header`; missing or malformed is 400.
//!
//! # Examples
//!
//! ```rust,ignore
//! use tako::extractors::typed_header::TypedHeader;
//! use headers::UserAgent;
//!
//! async fn handler(TypedHeader(ua): TypedHeader<UserAgent>) -> String {
//!   format!("ua = {ua}")
//! }
//! ```

use http::StatusCode;
use http::request::Parts;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::FromRequestParts;
use tako_rs_core::extractors::Ready;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Request;

pub struct TypedHeader<H>(pub H);

/// Rejection of [`TypedHeader`], carrying the header name.
#[derive(Debug)]
#[non_exhaustive]
pub enum TypedHeaderRejection {
  Missing(&'static str),
  Invalid { name: &'static str, error: String },
}

impl std::fmt::Display for TypedHeaderRejection {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Missing(name) => write!(f, "missing required header: {name}"),
      Self::Invalid { name, error } => write!(f, "invalid header `{name}`: {error}"),
    }
  }
}

impl std::error::Error for TypedHeaderRejection {}

impl Responder for TypedHeaderRejection {
  fn into_response(self) -> tako_rs_core::types::Response {
    tako_rs_core::responder::FrameworkGenerated::mark(
      (StatusCode::BAD_REQUEST, self.to_string()).into_response(),
    )
  }
}

fn decode<H>(headers: &http::HeaderMap) -> Result<H, TypedHeaderRejection>
where
  H: headers::Header,
{
  let name = H::name().as_str();
  if !headers.contains_key(H::name()) {
    return Err(TypedHeaderRejection::Missing(name));
  }
  H::decode(&mut headers.get_all(H::name()).iter()).map_err(|e| TypedHeaderRejection::Invalid {
    name,
    error: e.to_string(),
  })
}

impl<'a, H> FromRequest<'a> for TypedHeader<H>
where
  H: headers::Header + Send + 'a,
{
  type Error = TypedHeaderRejection;
  const ENTRIES: Entries = Entries::NONE;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(decode::<H>(req.headers()).map(TypedHeader))
  }
}

impl<'a, H> FromRequestParts<'a> for TypedHeader<H>
where
  H: headers::Header + Send + 'a,
{
  type Error = TypedHeaderRejection;
  const ENTRIES: Entries = Entries::NONE;
  const READY: Ready = Ready::Always;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(decode::<H>(&parts.headers).map(TypedHeader))
  }
}
