use http::HeaderValue;
use http::header::InvalidHeaderValue;
use tako_rs_core::types::Request;

use super::layer::Config;
use crate::check;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SameSite {
  Strict,
  Lax,
  None,
}

impl SameSite {
  pub(crate) fn as_str(self) -> &'static str {
    match self {
      SameSite::Strict => "Strict",
      SameSite::Lax => "Lax",
      SameSite::None => "None",
    }
  }
}

pub(crate) fn generate_session_id() -> String {
  // 122 random bits: unguessable, but do not advertise it as 128-bit secure.
  uuid::Uuid::new_v4().simple().to_string()
}

pub(crate) fn extract_cookie_value<'a>(req: &'a Request, cookie_name: &str) -> Option<&'a str> {
  req
    .headers()
    .get(http::header::COOKIE)
    .and_then(|v| v.to_str().ok())
    .and_then(|cookies| {
      cookies.split(';').find_map(|pair| {
        let pair = pair.trim();
        let (name, value) = pair.split_once('=')?;
        if name.trim() == cookie_name {
          Some(value.trim())
        } else {
          None
        }
      })
    })
}

/// The session cookie's lines, with everything that is the same for every session prepared.
pub(super) struct Cookie {
  pub(super) name: String,
  /// From the path to the lifetime.
  scope: String,
  flags: String,
}

impl Cookie {
  pub(super) fn new(config: Config) -> Self {
    let domain = config.domain.as_deref();
    check::cookie(
      &config.cookie_name,
      config.secure,
      config.same_site,
      &config.path,
      domain,
    );
    let mut scope = format!("; Path={}", config.path);
    if let Some(domain) = domain {
      scope.push_str("; Domain=");
      scope.push_str(domain);
    }
    scope.push_str("; Max-Age=");
    let mut flags = String::new();
    if config.http_only {
      flags.push_str("; HttpOnly");
    }
    if config.secure {
      flags.push_str("; Secure");
    }
    flags.push_str("; SameSite=");
    flags.push_str(config.same_site.as_str());
    Self {
      name: config.cookie_name,
      scope,
      flags,
    }
  }

  pub(super) fn of(&self, id: &str, max_age: u64) -> Result<HeaderValue, InvalidHeaderValue> {
    let max_age = max_age.to_string();
    let parts = [&self.name, "=", id, &self.scope, &max_age, &self.flags];
    HeaderValue::try_from(parts.concat())
  }

  /// Ends the session at the client. Some honor only one of the two attributes.
  pub(super) fn expired(&self) -> Result<HeaderValue, InvalidHeaderValue> {
    let Self { name, scope, flags } = self;
    let line = format!("{name}={scope}0; Expires=Thu, 01 Jan 1970 00:00:00 GMT{flags}");
    HeaderValue::try_from(line)
  }
}
