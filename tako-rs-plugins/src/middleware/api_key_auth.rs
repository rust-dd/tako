//! API key authentication: a key passes when it matches a static key (compared in constant
//! time) or the verify callback accepts it.
//!
//! # Examples
//!
//! ```rust,ignore
//! use tako::middleware::api_key_auth::{ApiKeyAuth, ApiKeyLocation};
//! use tako::router::Router;
//!
//! // Single API key from header
//! let auth = ApiKeyAuth::new("secret-api-key");
//! let router = Router::new();
//! router.wrap(auth);
//!
//! // Multiple valid keys
//! let multi_auth = ApiKeyAuth::from_keys(["key1", "key2", "admin-key"]);
//!
//! // Custom header name
//! let custom_auth = ApiKeyAuth::new("secret")
//!     .header_name("X-Custom-Key");
//!
//! // From query parameter
//! let query_auth = ApiKeyAuth::new("secret")
//!     .location(ApiKeyLocation::Query("api_key"));
//!
//! // Dynamic verification
//! let dynamic_auth = ApiKeyAuth::with_verify(|key| {
//!     key.starts_with("valid_")
//! });
//! ```

use std::borrow::Cow;

use http::HeaderName;
use http::HeaderValue;
use http::StatusCode;
use http::header;
use subtle::Choice;
use subtle::ConstantTimeEq;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use crate::check;

/// Scans every candidate; timing can reveal a key's length but not its contents.
pub(super) fn constant_time_contains(input: &[u8], candidates: &[Vec<u8>]) -> bool {
  let mut found = Choice::from(0u8);
  for candidate in candidates {
    found |= input.ct_eq(candidate.as_slice());
  }
  bool::from(found)
}

/// A 401 that names how to authenticate.
pub(super) fn unauthorized(challenge: HeaderValue, body: impl Into<TakoBody>) -> Response {
  let headers = [(header::WWW_AUTHENTICATE, challenge)];
  (StatusCode::UNAUTHORIZED, headers, body.into()).into_response()
}

/// Defaults to the `X-API-Key` header.
#[derive(Clone)]
#[non_exhaustive]
pub enum ApiKeyLocation {
  Header(&'static str),
  Query(&'static str),
  /// Tries the header first, then the query parameter.
  HeaderOrQuery(&'static str, &'static str),
}

impl Default for ApiKeyLocation {
  fn default() -> Self {
    Self::Header("X-API-Key")
  }
}

/// Custom verification closure for [`ApiKeyAuth`].
pub type ApiKeyVerifyFn = Box<dyn Fn(&str) -> bool + Send + Sync + 'static>;

/// Rejects a missing or unknown key with 401 and `WWW-Authenticate: ApiKey`.
///
/// # Examples
///
/// ```rust
/// use tako::middleware::api_key_auth::{ApiKeyAuth, ApiKeyLocation};
///
/// // Simple static key
/// let auth = ApiKeyAuth::new("my-secret-key");
///
/// // Multiple keys with custom location
/// let auth = ApiKeyAuth::from_keys(["key1", "key2"])
///     .location(ApiKeyLocation::Query("apikey"));
///
/// // Dynamic verification
/// let auth = ApiKeyAuth::with_verify(|key| {
///     // Lookup in database, validate format, etc.
///     key.len() == 32 && key.chars().all(|c| c.is_ascii_hexdigit())
/// });
/// ```
pub struct ApiKeyAuth {
  keys: Vec<Vec<u8>>,
  verify: Option<ApiKeyVerifyFn>,
  /// Looked in first.
  header: Option<HeaderName>,
  query: Option<&'static str>,
}

impl ApiKeyAuth {
  /// Panics on an empty key, or one with white space around it.
  #[track_caller]
  pub fn new(key: impl Into<String>) -> Self {
    Self::from_keys([key])
  }

  /// Panics on an empty key, or one with white space around it.
  #[track_caller]
  pub fn from_keys<I>(keys: I) -> Self
  where
    I: IntoIterator,
    I::Item: Into<String>,
  {
    let mut known = Vec::new();
    for key in keys {
      known.push(check::secret("API key", key.into()).into_bytes());
    }
    Self::build(known, None)
  }

  pub fn with_verify<F>(f: F) -> Self
  where
    F: Fn(&str) -> bool + Send + Sync + 'static,
  {
    Self::build(Vec::new(), Some(Box::new(f)))
  }

  /// Panics on an empty key, or one with white space around it.
  #[track_caller]
  pub fn from_keys_with_verify<I, F>(keys: I, f: F) -> Self
  where
    I: IntoIterator,
    I::Item: Into<String>,
    F: Fn(&str) -> bool + Send + Sync + 'static,
  {
    Self {
      verify: Some(Box::new(f)),
      ..Self::from_keys(keys)
    }
  }

  fn build(keys: Vec<Vec<u8>>, verify: Option<ApiKeyVerifyFn>) -> Self {
    let auth = Self {
      keys,
      verify,
      header: None,
      query: None,
    };
    auth.location(ApiKeyLocation::default())
  }

  /// Panics on a header name that no header can have.
  #[track_caller]
  pub fn location(mut self, location: ApiKeyLocation) -> Self {
    (self.header, self.query) = match location {
      ApiKeyLocation::Header(header) => (Some(check::header_name(header)), None),
      ApiKeyLocation::Query(query) => (None, Some(query)),
      ApiKeyLocation::HeaderOrQuery(header, query) => {
        (Some(check::header_name(header)), Some(query))
      }
    };
    self
  }

  /// Panics on a name that no header can have.
  #[track_caller]
  pub fn header_name(self, name: &'static str) -> Self {
    self.location(ApiKeyLocation::Header(name))
  }

  pub fn query_param(self, name: &'static str) -> Self {
    self.location(ApiKeyLocation::Query(name))
  }

  fn find<'a>(&self, req: &'a Request) -> Option<Cow<'a, str>> {
    let header = self.header.as_ref().and_then(|name| header_key(req, name));
    header.or_else(|| query_key(req, self.query?))
  }

  fn accepts(&self, key: &str) -> bool {
    constant_time_contains(key.as_bytes(), &self.keys)
      || self.verify.as_ref().is_some_and(|verify| verify(key))
  }
}

fn header_key<'a>(req: &'a Request, name: &HeaderName) -> Option<Cow<'a, str>> {
  req
    .headers()
    .get(name)
    .and_then(|v| v.to_str().ok())
    .map(|s| Cow::Borrowed(s.trim()))
}

fn query_key<'a>(req: &'a Request, name: &str) -> Option<Cow<'a, str>> {
  req.uri().query().and_then(|q| {
    url::form_urlencoded::parse(q.as_bytes())
      .find(|(k, _)| k == name)
      .map(|(_, v)| v)
  })
}

impl<M: Mode> Hook<M> for ApiKeyAuth {
  type Carry = ();

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<(), Response> {
    let why = match self.find(req) {
      None => "API key is missing",
      Some(key) if self.accepts(&key) => return Ok(()),
      Some(_) => "Invalid API key",
    };
    Err(unauthorized(HeaderValue::from_static("ApiKey"), why))
  }

  fn after(&self, (): (), response: Response) -> After<M> {
    After::Ready(response)
  }
}

install_hook!(ApiKeyAuth);
