use std::sync::Arc;

use url::Host;

use super::config::CorsConfigError;
use crate::origin;

#[derive(Clone)]
#[non_exhaustive]
pub enum OriginMatcher {
  /// What a plain string converts into.
  Exact(String),
  /// `acme.example.com` matches that host and every one below it, on any scheme and port.
  Suffix(String),
  /// Custom predicate. Receives the verbatim `Origin` header value.
  Custom(Arc<dyn Fn(&str) -> bool + Send + Sync + 'static>),
}

impl OriginMatcher {
  /// The matcher with its text in the form in which browsers send origins.
  pub(crate) fn prepared(self) -> Result<Self, CorsConfigError> {
    Ok(match self {
      Self::Exact(origin) => Self::Exact(exact(origin)?),
      Self::Suffix(host) => match Host::parse(&host) {
        Ok(Host::Domain(named)) if !named.starts_with('.') && !named.contains('*') => {
          Self::Suffix(named)
        }
        _ => return Err(CorsConfigError::InvalidSuffix(host)),
      },
      Self::Custom(matches) => Self::Custom(matches),
    })
  }

  pub(crate) fn matches(&self, origin: &str) -> bool {
    match self {
      Self::Exact(s) => s == origin,
      Self::Suffix(s) => {
        // `Url` handles IPv6 literals and userinfo that naive splitting gets wrong.
        let Ok(url) = url::Url::parse(origin) else {
          return false;
        };
        let host = url.host_str().unwrap_or_default();
        !host.is_empty()
          && host
            .strip_suffix(s.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
      }
      Self::Custom(f) => f(origin),
    }
  }
}

/// `null` is the origin of sandboxed documents.
pub(crate) fn exact(setting: String) -> Result<String, CorsConfigError> {
  if setting == "null" {
    return Ok(setting);
  }
  origin::named(&setting).ok_or(CorsConfigError::InvalidOrigin(setting))
}

impl<S: Into<String>> From<S> for OriginMatcher {
  fn from(value: S) -> Self {
    Self::Exact(value.into())
  }
}
