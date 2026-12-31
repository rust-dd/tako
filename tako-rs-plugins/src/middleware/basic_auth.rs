//! RFC 7617 Basic authentication against static credentials (compared in constant time)
//! and/or a verify callback.
//!
//! # Examples
//!
//! ```rust
//! use tako::middleware::basic_auth::BasicAuth;
//! use tako::router::Router;
//!
//! // Single user.
//! let auth = BasicAuth::single("admin", "password");
//! let router = Router::new();
//! router.wrap(auth);
//!
//! // Multiple users with custom realm.
//! let multi = BasicAuth::multiple([
//!     ("alice", "secret1"),
//!     ("bob", "secret2"),
//! ]).realm("Admin Area");
//!
//! // Dynamic verify callback — returns `bool`, not a user object.
//! let dynamic = BasicAuth::with_verify(|username, password| {
//!     username == "user" && password == "pass"
//! });
//! ```

use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http::HeaderValue;
use http::header::AUTHORIZATION;
use subtle::Choice;
use subtle::ConstantTimeEq;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::router::Mode;
use tako_rs_core::types::BuildHasher;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::api_key_auth::unauthorized;
use super::bearer_auth::credentials;

/// Custom verification closure for [`BasicAuth`].
pub type BasicAuthVerifyFn = Box<dyn Fn(&str, &str) -> bool + Send + Sync + 'static>;

/// Credentials pass when a static pair matches or the verify callback accepts them.
///
/// ```rust
/// use tako::middleware::basic_auth::BasicAuth;
/// let auth = BasicAuth::with_verify(|user, password| user == "admin" && password == "secret");
/// ```
pub struct BasicAuth {
  users: HashMap<String, String, BuildHasher>,
  verify: Option<BasicAuthVerifyFn>,
  challenge: HeaderValue,
}

impl BasicAuth {
  /// Panics when both are empty, or on a user with a colon, which ends the name in a request.
  #[track_caller]
  pub fn single(user: impl Into<String>, pass: impl Into<String>) -> Self {
    Self::multiple([(user, pass)])
  }

  /// Panics like [`Self::single`].
  #[track_caller]
  pub fn multiple<I, T, P>(pairs: I) -> Self
  where
    I: IntoIterator<Item = (T, P)>,
    T: Into<String>,
    P: Into<String>,
  {
    let mut users = HashMap::default();
    for (user, pass) in pairs {
      let (user, pass) = (user.into(), pass.into());
      assert!(
        !(user.is_empty() && pass.is_empty()),
        "the credentials are empty"
      );
      assert!(!user.contains(':'), "the user {user:?} contains a colon");
      users.insert(user, pass);
    }
    Self {
      users,
      verify: None,
      challenge: challenge("Restricted"),
    }
  }

  pub fn with_verify<F>(cb: F) -> Self
  where
    F: Fn(&str, &str) -> bool + Send + Sync + 'static,
  {
    Self {
      users: HashMap::default(),
      verify: Some(Box::new(cb)),
      challenge: challenge("Restricted"),
    }
  }

  /// Panics like [`Self::single`].
  #[track_caller]
  pub fn users_with_verify<I, S, F>(pairs: I, cb: F) -> Self
  where
    I: IntoIterator<Item = (S, S)>,
    S: Into<String>,
    F: Fn(&str, &str) -> bool + Send + Sync + 'static,
  {
    Self {
      verify: Some(Box::new(cb)),
      ..Self::multiple(pairs)
    }
  }

  /// Defaults to `Restricted`. Panics on a control character.
  #[track_caller]
  pub fn realm(mut self, r: &'static str) -> Self {
    self.challenge = challenge(r);
    self
  }

  /// Whether `decoded`, `user:password`, names a known user or passes the callback.
  fn accepts(&self, decoded: &[u8]) -> bool {
    let Some((user, pass)) = (std::str::from_utf8(decoded).ok()).and_then(|s| s.split_once(':'))
    else {
      return false;
    };
    // Scan every entry and compare both fields so the time to 401 leaks neither whether the
    // user exists nor a matching password prefix.
    let mut known = Choice::from(0u8);
    for (known_user, known_pass) in &self.users {
      known |=
        known_user.as_bytes().ct_eq(user.as_bytes()) & known_pass.as_bytes().ct_eq(pass.as_bytes());
    }
    bool::from(known) || (self.verify.as_ref()).is_some_and(|verify| verify(user, pass))
  }
}

#[track_caller]
fn challenge(realm: &str) -> HeaderValue {
  let quoted = realm.replace('\\', "\\\\").replace('"', "\\\"");
  let Ok(challenge) = HeaderValue::from_str(&format!("Basic realm=\"{quoted}\"")) else {
    panic!("the realm {realm:?} contains a control character");
  };
  challenge
}

impl<M: Mode> Hook<M> for BasicAuth {
  type Carry = ();

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<(), Response> {
    let sent = credentials(req.headers().get(AUTHORIZATION), "Basic");
    match sent.and_then(|text| STANDARD.decode(text).ok()) {
      Some(decoded) if self.accepts(&decoded) => Ok(()),
      Some(_) => Err(unauthorized(self.challenge.clone(), ())),
      None => Err(unauthorized(self.challenge.clone(), "Missing credentials")),
    }
  }

  fn after(&self, (): (), response: Response) -> After<M> {
    After::Ready(response)
  }
}

install_hook!(BasicAuth);
