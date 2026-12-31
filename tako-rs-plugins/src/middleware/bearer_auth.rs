//! RFC 6750 Bearer authentication: a token passes when it matches a static token (compared
//! in constant time) or the verify callback accepts it.
//!
//! # Examples
//!
//! ```rust
//! use tako::middleware::bearer_auth::BearerAuth;
//! use tako::router::Router;
//!
//! // Single static token.
//! let auth = BearerAuth::static_token("secret-api-key");
//! let router = Router::new();
//! router.wrap(auth);
//!
//! // Multiple valid tokens.
//! let multi = BearerAuth::static_tokens([
//!     "token1",
//!     "token2",
//!     "admin-token",
//! ]);
//!
//! // Dynamic verify callback — returns `bool`, not a claims object.
//! let dynamic = BearerAuth::with_verify(|token| token.starts_with("user_"));
//! ```

use http::HeaderValue;
use http::header::AUTHORIZATION;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::api_key_auth::constant_time_contains;
use super::api_key_auth::unauthorized;
use crate::check;

/// Custom verification closure for [`BearerAuth`].
pub type BearerAuthVerifyFn = Box<dyn Fn(&str) -> bool + Send + Sync + 'static>;

/// Rejects a missing or unknown token with 401 and a `WWW-Authenticate: Bearer` challenge.
///
/// ```rust
/// use tako::middleware::bearer_auth::BearerAuth;
/// let auth = BearerAuth::with_verify(|token| token == "valid-token");
/// ```
pub struct BearerAuth {
  tokens: Vec<Vec<u8>>,
  verify: Option<BearerAuthVerifyFn>,
}

impl BearerAuth {
  /// Panics on an empty token, or one with white space around it.
  #[track_caller]
  pub fn static_token(token: impl Into<String>) -> Self {
    Self::static_tokens([token])
  }

  /// Panics on an empty token, or one with white space around it.
  #[track_caller]
  pub fn static_tokens<I>(tokens: I) -> Self
  where
    I: IntoIterator,
    I::Item: Into<String>,
  {
    let mut known = Vec::new();
    for token in tokens {
      known.push(check::secret("bearer token", token.into()).into_bytes());
    }
    Self {
      tokens: known,
      verify: None,
    }
  }

  pub fn with_verify<F>(f: F) -> Self
  where
    F: Fn(&str) -> bool + Send + Sync + 'static,
  {
    Self {
      tokens: Vec::new(),
      verify: Some(Box::new(f)),
    }
  }

  /// Panics on an empty token, or one with white space around it.
  #[track_caller]
  pub fn static_tokens_with_verify<I, F>(tokens: I, f: F) -> Self
  where
    I: IntoIterator,
    I::Item: Into<String>,
    F: Fn(&str) -> bool + Send + Sync + 'static,
  {
    Self {
      verify: Some(Box::new(f)),
      ..Self::static_tokens(tokens)
    }
  }

  fn accepts(&self, token: &str) -> bool {
    constant_time_contains(token.as_bytes(), &self.tokens)
      || self.verify.as_ref().is_some_and(|verify| verify(token))
  }
}

/// The challenge of a 401 that asks for a bearer token.
pub(super) const BEARER: HeaderValue = HeaderValue::from_static("Bearer");

/// The credentials an `Authorization` header has for `scheme`, whose name is case-insensitive
/// (RFC 7235 §2.1).
pub(super) fn credentials<'a>(header: Option<&'a HeaderValue>, scheme: &str) -> Option<&'a str> {
  let (sent, credentials) = header?.to_str().ok()?.trim_start().split_once(' ')?;
  (sent.eq_ignore_ascii_case(scheme)).then(|| credentials.trim())
}

impl<M: Mode> Hook<M> for BearerAuth {
  type Carry = ();

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<(), Response> {
    match credentials(req.headers().get(AUTHORIZATION), "Bearer") {
      Some(token) if self.accepts(token) => Ok(()),
      Some(_) => Err(unauthorized(BEARER, ())),
      // RFC 6750 §3: a missing credential gets a challenge too, so the client can retry.
      None => Err(unauthorized(BEARER, "Token is missing")),
    }
  }

  fn after(&self, (): (), response: Response) -> After<M> {
    After::Ready(response)
  }
}

install_hook!(BearerAuth);
