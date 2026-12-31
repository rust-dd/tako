use std::fmt;

use anyhow::Result;
use http::HeaderName;
use http::Method;

use super::origin;
use super::origin::OriginMatcher;

/// With no origins or matchers, every origin is allowed and `*` is sent.
#[derive(Clone)]
pub(crate) struct Config {
  /// Such as `https://app.example.com`; `null` is the origin of sandboxed documents.
  pub(crate) origins: Vec<String>,
  pub(crate) origin_matchers: Vec<OriginMatcher>,
  pub(crate) methods: Vec<Method>,
  pub(crate) headers: Vec<HeaderName>,
  pub(crate) exposed: Vec<HeaderName>,
  pub(crate) allow_credentials: bool,
  pub(crate) max_age_secs: Option<u32>,
  pub(crate) allow_private_network: bool,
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
  /// The configuration with every origin in the form in which browsers send it, unless no request
  /// can have it. Browsers also refuse credentials together with a `*` origin.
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
