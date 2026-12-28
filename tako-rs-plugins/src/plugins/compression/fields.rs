//! The request and response fields compression decides on, each map read in one pass instead of a
//! lookup per field.

use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::header::ACCEPT_ENCODING;
use http::header::AUTHORIZATION;
use http::header::CACHE_CONTROL;
use http::header::CONTENT_ENCODING;
use http::header::CONTENT_RANGE;
use http::header::CONTENT_TYPE;
use http::header::COOKIE;
use http::header::PROXY_AUTHORIZATION;
use http::header::SET_COOKIE;
use http::header::VARY;
use tako_rs_core::types::Response;

use super::config::Config;
use super::encoding::Encoding;
use super::negotiate::choose_encoding;

/// The coding the request accepts, and whether it carries credentials that make its response a
/// CRIME/BREACH target; deliberately broad: any auth header or cookie.
pub(super) fn request(headers: &HeaderMap, cfg: &Config) -> (Option<Encoding>, bool) {
  let mut accepted = None;
  let mut credentials = false;
  for (name, value) in headers {
    if name == ACCEPT_ENCODING {
      accepted.get_or_insert(value);
    } else if name == AUTHORIZATION || name == PROXY_AUTHORIZATION || name == COOKIE {
      credentials = true;
    }
  }
  let chosen = accepted
    .and_then(|value| value.to_str().ok())
    .and_then(|value| choose_encoding(value, &cfg.enabled));
  (chosen, cfg.protect_sensitive && credentials)
}

/// What the fields of a response that may be compressed say about it.
pub(super) struct Verdict {
  pub(super) event_stream: bool,
  /// Whether `Vary` already lists `Accept-Encoding`.
  pub(super) varies: bool,
}

/// `None` when the response must be sent as it is.
pub(super) fn response(resp: &Response, cfg: &Config, authenticated: bool) -> Option<Verdict> {
  let status = resp.status();
  // CRIME/BREACH: compressing secrets beside attacker-controlled content leaks them through
  // the compressed length.
  if !status.is_success()
    || matches!(
      status,
      StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::PARTIAL_CONTENT
    )
    || authenticated
  {
    return None;
  }
  let mut content_type = None;
  let mut varies = false;
  for (name, value) in resp.headers() {
    if name == CONTENT_RANGE
      || name == CONTENT_ENCODING
      || (cfg.protect_sensitive && name == SET_COOKIE)
      || (name == CACHE_CONTROL && lists(value, "no-transform"))
    {
      return None;
    }
    if name == CONTENT_TYPE {
      content_type.get_or_insert(value);
    } else if name == VARY {
      varies |= lists(value, "Accept-Encoding");
    }
  }
  let mut event_stream = false;
  if let Some(value) = content_type {
    let text = value.to_str().unwrap_or("");
    let mime = text.split(';').next().unwrap_or(text).trim();
    if !cfg.content_types.matches(mime) {
      return None;
    }
    event_stream = mime.eq_ignore_ascii_case("text/event-stream");
  }
  Some(Verdict {
    event_stream,
    varies,
  })
}

fn lists(value: &HeaderValue, entry: &str) -> bool {
  value.to_str().is_ok_and(|s| {
    s.split(',')
      .any(|token| token.trim().eq_ignore_ascii_case(entry))
  })
}
