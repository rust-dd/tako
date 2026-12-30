//! JSON bodies parsed by `simd_json` (`SimdJson`, feature `simd-json-impl`) or `sonic_rs`
//! (`SonicJson`, feature `simd-sonic`).
//!
//! # Examples
//!
//! ```
//! use tako::extractors::simdjson::SimdJson;
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Deserialize, Serialize)]
//! struct User {
//!     name: String,
//!     email: String,
//!     age: u32,
//! }
//!
//! async fn create_user_handler(SimdJson(user): SimdJson<User>) -> SimdJson<User> {
//!     println!("Creating user: {}", user.name);
//!     // Process user creation...
//!     SimdJson(user)
//! }
//! ```
//!
//! ```
//! use tako::extractors::simdjson::SonicJson;
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Deserialize, Serialize)]
//! struct User {
//!     name: String,
//!     email: String,
//!     age: u32,
//! }
//!
//! async fn create_user_handler(SonicJson(user): SonicJson<User>) -> SonicJson<User> {
//!     println!("Creating user: {}", user.name);
//!     // Process user creation...
//!     SonicJson(user)
//! }
//! ```

#[cfg(feature = "simd-json-impl")]
use std::cell::Cell;

use http::StatusCode;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::Ready;
use tako_rs_core::extractors::body::collect_body;
use tako_rs_core::extractors::is_json_content_type;
use tako_rs_core::extractors::json::Json;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

/// JSON parsed in place by `simd_json`; the route's body limit applies. Also a responder.
///
/// # Examples
///
/// ```
/// use tako::extractors::simdjson::SimdJson;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Deserialize, Serialize)]
/// struct ApiResponse {
///     success: bool,
///     message: String,
/// }
///
/// async fn api_handler(SimdJson(request): SimdJson<ApiResponse>) -> SimdJson<ApiResponse> {
///     // Process the request...
///     SimdJson(ApiResponse {
///         success: true,
///         message: "Request processed successfully".to_string(),
///     })
/// }
/// ```
#[doc(alias = "simdjson")]
#[cfg(feature = "simd-json-impl")]
pub struct SimdJson<T>(pub T);

#[cfg(feature = "simd-json-impl")]
tako_rs_core::validate_inner!(SimdJson<T>, 0);

/// Rejection of the SIMD JSON extractors; a body read error keeps its own status, else 400.
#[derive(Debug)]
#[non_exhaustive]
pub enum SimdJsonError {
  /// Also returned when the `Content-Type` header is missing.
  InvalidContentType,
  BodyReadError(tako_rs_core::extractors::body::BodyReadError),
  DeserializationError(String),
}

impl std::fmt::Display for SimdJsonError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::InvalidContentType => f.write_str("Invalid content type; expected JSON"),
      Self::BodyReadError(error) => write!(f, "Failed to read request body: {error}"),
      Self::DeserializationError(error) => write!(f, "Failed to deserialize JSON: {error}"),
    }
  }
}

impl std::error::Error for SimdJsonError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::BodyReadError(error) => Some(error),
      _ => None,
    }
  }
}

impl Responder for SimdJsonError {
  fn into_response(self) -> Response {
    let message = self.to_string();
    tako_rs_core::responder::FrameworkGenerated::mark(match self {
      Self::BodyReadError(error) => error.respond(message),
      _ => (StatusCode::BAD_REQUEST, message).into_response(),
    })
  }
}

/// Longest body whose parse buffers the thread keeps for the next one.
#[cfg(feature = "simd-json-impl")]
const MAX_POOLED: usize = 64 * 1024;

#[cfg(feature = "simd-json-impl")]
thread_local! {
  static BUFFERS: Cell<Option<simd_json::Buffers>> = const { Cell::new(None) };
}

#[cfg(feature = "simd-json-impl")]
fn parse<T: DeserializeOwned>(body: &mut [u8]) -> simd_json::Result<T> {
  if body.len() > MAX_POOLED {
    return simd_json::from_slice(body);
  }
  let mut buffers = BUFFERS.take().unwrap_or_default();
  let value = simd_json::serde::from_slice_with_buffers(body, &mut buffers);
  BUFFERS.set(Some(buffers));
  value
}

#[cfg(feature = "simd-json-impl")]
impl<'a, T> FromRequest<'a> for SimdJson<T>
where
  T: DeserializeOwned + Send + 'a,
{
  type Error = SimdJsonError;
  const ENTRIES: Entries = Entries::BODY_LIMIT;
  const READY: Ready = Ready::IfBuffered;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      if !is_json_content_type(req.headers()) {
        return Err(SimdJsonError::InvalidContentType);
      }

      let bytes = collect_body(req)
        .await
        .map_err(SimdJsonError::BodyReadError)?;

      // simd_json parses in place; `try_into_mut` skips the copy when the buffer is unshared.
      let mut owned: Vec<u8> = match bytes.try_into_mut() {
        Ok(bm) => bm.into(),
        Err(b) => b.to_vec(),
      };

      let data =
        parse::<T>(&mut owned).map_err(|e| SimdJsonError::DeserializationError(e.to_string()))?;

      Ok(SimdJson(data))
    }
  }
}

#[cfg(feature = "simd-json-impl")]
impl<T> Responder for SimdJson<T>
where
  T: Serialize,
{
  /// A serialization error becomes a plain-text 500.
  fn into_response(self) -> Response {
    Json(self.0).into_response()
  }
}

/// JSON parsed by `sonic_rs`; the route's body limit applies. Also a responder.
///
/// # Examples
///
/// ```
/// use tako::extractors::simdjson::SonicJson;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Deserialize, Serialize)]
/// struct ApiResponse {
///     ok: bool,
/// }
///
/// async fn api_handler(SonicJson(_request): SonicJson<ApiResponse>) -> SonicJson<ApiResponse> {
///     SonicJson(ApiResponse { ok: true })
/// }
/// ```
#[doc(alias = "sonicjson")]
#[cfg(feature = "simd-sonic")]
pub struct SonicJson<T>(pub T);

#[cfg(feature = "simd-sonic")]
tako_rs_core::validate_inner!(SonicJson<T>, 0);

#[cfg(feature = "simd-sonic")]
impl<'a, T> FromRequest<'a> for SonicJson<T>
where
  T: DeserializeOwned + Send + 'a,
{
  type Error = SimdJsonError;
  const ENTRIES: Entries = Entries::BODY_LIMIT;
  const READY: Ready = Ready::IfBuffered;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      if !is_json_content_type(req.headers()) {
        return Err(SimdJsonError::InvalidContentType);
      }

      let bytes = collect_body(req)
        .await
        .map_err(SimdJsonError::BodyReadError)?;

      let data = sonic_rs::from_slice::<T>(&bytes)
        .map_err(|e| SimdJsonError::DeserializationError(e.to_string()))?;

      Ok(SonicJson(data))
    }
  }
}

#[cfg(feature = "simd-sonic")]
impl<T> Responder for SonicJson<T>
where
  T: Serialize,
{
  /// A serialization error becomes a plain-text 500.
  fn into_response(self) -> Response {
    Json(self.0).into_response()
  }
}
