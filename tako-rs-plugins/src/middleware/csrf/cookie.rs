use http::HeaderValue;
use tako_rs_core::types::Response;

use super::config::Csrf;
use super::token::build_cookie;
use super::token::generate_csrf_token;
use crate::middleware::session::Session;

/// A handler pins the next CSRF token (e.g. at login) with a `__csrf_seed` Set-Cookie;
/// [`ensure_csrf_cookie`] removes the marker before the response is sent.
pub(crate) fn req_session_token(resp: &Response) -> Option<String> {
  resp
    .headers()
    .get_all(http::header::SET_COOKIE)
    .iter()
    .filter_map(|v| v.to_str().ok())
    .find_map(|s| {
      let pair = s.split(';').next()?;
      let (name, value) = pair.split_once('=')?;
      if name.trim() == "__csrf_seed" {
        Some(value.trim().to_string())
      } else {
        None
      }
    })
}

fn set_cookie_name(line: &str) -> &str {
  let first = line.split(';').next().unwrap_or("");
  first
    .split_once('=')
    .map_or(first.trim(), |(name, _)| name.trim())
}

pub(crate) fn strip_csrf_seed_cookie(resp: &mut Response) {
  let is_seed = |v: &HeaderValue| set_cookie_name(v.to_str().unwrap_or("")) == "__csrf_seed";
  let headers = resp.headers_mut();
  let cookies = headers.get_all(http::header::SET_COOKIE);
  if !cookies.iter().any(is_seed) {
    return;
  }
  let kept = (cookies.iter().filter(|v| !is_seed(v)).cloned()).collect::<Vec<_>>();
  headers.remove(http::header::SET_COOKIE);
  for v in kept {
    headers.append(http::header::SET_COOKIE, v);
  }
}

/// Sends a cookie with `token`, or with a new one, unless the handler set the cookie itself.
pub(crate) fn ensure_csrf_cookie(
  resp: &mut Response,
  config: &Csrf,
  token: Option<String>,
  session: Option<&Session>,
) {
  strip_csrf_seed_cookie(resp);
  let already_set = resp
    .headers()
    .get_all(http::header::SET_COOKIE)
    .iter()
    .filter_map(|v| v.to_str().ok())
    .any(|s| set_cookie_name(s) == config.cookie_name);
  if already_set {
    return;
  }
  let token = token.unwrap_or_else(generate_csrf_token);
  let cookie = build_cookie(&config.cookie_name, &token, config.secure, config.same_site);
  let cookie = HeaderValue::try_from(cookie);
  let session = session.filter(|_| config.bind_to_session);
  if let Some(session) = session {
    session.set_relaxed(&config.session_key, token);
  }
  let Ok(cookie) = cookie else {
    return;
  };
  if let Some(session) = session {
    session.defer_cookie(&config.session_key, cookie);
  } else {
    (resp.headers_mut()).append(http::header::SET_COOKIE, cookie);
  }
}
