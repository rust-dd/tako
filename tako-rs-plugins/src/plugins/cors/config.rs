use std::fmt;

use anyhow::Result;
use http::HeaderName;
use http::Method;

use super::origin;
use super::origin::OriginMatcher;

/// With no origins or matchers, every origin is allowed and `*` is sent.
///
/// # Examples
///
/// ```rust
/// use tako::plugins::cors::Config;
/// use http::{Method, HeaderName};
///
/// let mut config = Config::default();
/// config.origins = vec!["https://app.example.com".to_string()];
/// config.methods = vec![Method::GET, Method::POST];
/// config.headers = vec![HeaderName::from_static("x-api-key")];
/// config.allow_credentials = true;
/// assert!(config.validate().is_ok());
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
  /// Such as `https://app.example.com`; `null` is the origin of sandboxed documents.
  pub origins: Vec<String>,
  /// Checked in addition to `origins`.
  pub origin_matchers: Vec<OriginMatcher>,
  pub methods: Vec<Method>,
  /// Empty sends `*`, or with credentials reflects the requested headers.
  pub headers: Vec<HeaderName>,
  /// Response headers that scripts may read.
  pub exposed: Vec<HeaderName>,
  /// Requires an explicit origin; see [`Self::validate`].
  pub allow_credentials: bool,
  /// Preflight cache lifetime.
  pub max_age_secs: Option<u32>,
  /// Answers a preflight's `Access-Control-Request-Private-Network: true`, which Chrome
  /// requires before public pages may call private-network hosts.
  pub allow_private_network: bool,
}

impl Default for Config {
  fn default() -> Self {
    Self {
      origins: Vec::new(),
      origin_matchers: Vec::new(),
      methods: vec![
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::OPTIONS,
      ],
      headers: Vec::new(),
      exposed: Vec::new(),
      allow_credentials: false,
      max_age_secs: Some(3600),
      allow_private_network: false,
    }
  }
}

impl Config {
  /// Rejects origins that no request can have, and header combinations browsers refuse, such
  /// as credentials with a `*` origin.
  pub fn validate(&self) -> Result<(), CorsConfigError> {
    self.clone().prepared().map(drop)
  }

  /// The configuration with every origin in the form in which browsers send it.
  pub(crate) fn prepared(mut self) -> Result<Self, CorsConfigError> {
    if self.allow_credentials && self.origins.is_empty() && self.origin_matchers.is_empty() {
      return Err(CorsConfigError::CredentialsWithWildcardOrigin);
    }
    let (origins, matchers) = (self.origins.into_iter(), self.origin_matchers.into_iter());
    self.origins = origins.map(origin::exact).collect::<Result<_, _>>()?;
    self.origin_matchers = matchers
      .map(OriginMatcher::prepared)
      .collect::<Result<_, _>>()?;
    Ok(self)
  }
}

/// Errors produced when constructing an invalid [`CorsPlugin`](super::CorsPlugin) configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CorsConfigError {
  /// Credentials without an explicit origin would pair them with `*`, which browsers reject.
  CredentialsWithWildcardOrigin,
  /// Not `scheme://host[:port]`, so it equals no request's origin.
  InvalidOrigin(String),
  /// Not a host name, so no origin ends with it.
  InvalidSuffix(String),
}

impl fmt::Display for CorsConfigError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::CredentialsWithWildcardOrigin => f.write_str(
        "CORS misconfiguration: allow_credentials = true requires at least one explicit \
         allowed origin; reflecting `*` together with credentials is rejected by browsers",
      ),
      Self::InvalidOrigin(origin) => write!(
        f,
        "{origin:?} is not an origin such as https://app.example.com; without any origin, every \
         one is allowed"
      ),
      Self::InvalidSuffix(suffix) => {
        write!(f, "{suffix:?} is not a host name such as example.com")
      }
    }
  }
}

impl std::error::Error for CorsConfigError {}
