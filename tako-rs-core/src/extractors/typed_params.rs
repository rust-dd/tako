//! Path parameters parsed field by field with `FromStr` into the struct `#[tako::route]`
//! generates (`get_user` → `GetUserParams`); errors name the offending field.

use core::fmt;

use http::StatusCode;
use http::request::Parts;

use crate::extractors::Entries;
use crate::extractors::FromRequest;
use crate::extractors::FromRequestParts;
use crate::extractors::Ready;
use crate::extractors::params::InvalidPathParam;
use crate::extractors::params::PathParams;
use crate::responder::Responder;
use crate::types::Request;
use crate::types::Response;

/// Trait implemented (via `#[tako::route]`) by structs that mirror a route's
/// path placeholders. Hand-written impls are also supported.
pub trait TypedParamsStruct: Sized {
  /// Builds `Self` from the request's [`PathParams`].
  fn from_path_params(pp: &PathParams) -> Result<Self, TypedParamsError>;
}

/// Extractor wrapper that delegates to [`TypedParamsStruct::from_path_params`].
pub struct TypedParams<T>(pub T);

crate::validate_inner!(TypedParams<T>, 0);

/// Errors produced by [`TypedParams`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TypedParamsError {
  /// The router never inserted `PathParams` (no dynamic segments matched).
  Missing,
  /// A placeholder declared by the typed struct was absent from the matched
  /// route. Usually indicates a typo in a hand-written `impl TypedParamsStruct`.
  MissingField(&'static str),
  /// The placeholder's value failed `FromStr` parsing.
  Parse(&'static str, String),
  /// The named placeholder's value does not percent-decode to UTF-8.
  InvalidUtf8(String),
}

impl fmt::Display for TypedParamsError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Missing => f.write_str("path parameters not found in request extensions"),
      Self::MissingField(name) => write!(f, "missing path param '{name}'"),
      Self::Parse(name, err) => write!(f, "invalid path param '{name}': {err}"),
      Self::InvalidUtf8(name) => write!(f, "invalid path param '{name}': not valid UTF-8"),
    }
  }
}

impl std::error::Error for TypedParamsError {}

impl Responder for TypedParamsError {
  fn into_response(self) -> Response {
    crate::responder::FrameworkGenerated::mark(match self {
      Self::Missing => (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Path parameters not found in request extensions",
      )
        .into_response(),
      Self::MissingField(_) | Self::Parse(_, _) | Self::InvalidUtf8(_) => {
        (StatusCode::BAD_REQUEST, self.to_string()).into_response()
      }
    })
  }
}

impl<T: TypedParamsStruct> TypedParams<T> {
  fn extract(extensions: &http::Extensions) -> Result<Self, TypedParamsError> {
    if let Some(params) = extensions.get::<PathParams>() {
      return T::from_path_params(params).map(Self);
    }
    Err(match extensions.get::<InvalidPathParam>() {
      Some(InvalidPathParam(name)) => TypedParamsError::InvalidUtf8(name.to_string()),
      None => TypedParamsError::Missing,
    })
  }
}

impl<'a, T> FromRequestParts<'a> for TypedParams<T>
where
  T: TypedParamsStruct + Send + 'a,
{
  type Error = TypedParamsError;
  const ENTRIES: Entries = Entries::PARAMS;
  const READY: Ready = Ready::Always;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(Self::extract(&parts.extensions))
  }
}

impl<'a, T> FromRequest<'a> for TypedParams<T>
where
  T: TypedParamsStruct + Send + 'a,
{
  type Error = TypedParamsError;
  const ENTRIES: Entries = Entries::PARAMS;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(Self::extract(req.extensions()))
  }
}
