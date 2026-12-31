//! [`Redirect`] responses and an HTTP-to-HTTPS redirect router.
//!
//! # Examples
//!
//! ```rust
//! use tako::{redirect, responder::Responder};
//!
//! async fn go_home() -> impl Responder {
//!     redirect::found("/")
//! }
//!
//! async fn login_redirect() -> impl Responder {
//!     // Preserve method (307) or change to GET (303) depending on needs
//!     redirect::temporary("/login")
//! }
//! ```

use http::StatusCode;
use http::header::HOST;
use http::header::LOCATION;

use crate::body::TakoBody;
use crate::responder::Responder;
use crate::types::Request;
use crate::types::Response;

/// A redirect response; a location that is not a valid header value answers 500 instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
  status: StatusCode,
  location: String,
}

impl Redirect {
  /// Create a redirect with a custom status code.
  #[inline]
  #[must_use]
  pub fn with_status(location: impl Into<String>, status: StatusCode) -> Self {
    Self {
      status,
      location: location.into(),
    }
  }

  /// 302 Found (common temporary redirect).
  #[inline]
  #[must_use]
  pub fn found(location: impl Into<String>) -> Self {
    Self::with_status(location, StatusCode::FOUND)
  }

  /// 303 See Other (commonly used after POST to redirect to a GET page).
  #[inline]
  #[must_use]
  pub fn see_other(location: impl Into<String>) -> Self {
    Self::with_status(location, StatusCode::SEE_OTHER)
  }

  /// 307 Temporary Redirect (preserves the HTTP method).
  #[inline]
  #[must_use]
  pub fn temporary(location: impl Into<String>) -> Self {
    Self::with_status(location, StatusCode::TEMPORARY_REDIRECT)
  }

  /// 301 Moved Permanently.
  #[inline]
  #[must_use]
  pub fn permanent_moved(location: impl Into<String>) -> Self {
    Self::with_status(location, StatusCode::MOVED_PERMANENTLY)
  }

  /// 308 Permanent Redirect.
  #[inline]
  #[must_use]
  pub fn permanent(location: impl Into<String>) -> Self {
    Self::with_status(location, StatusCode::PERMANENT_REDIRECT)
  }
}

impl Responder for Redirect {
  fn into_response(self) -> Response {
    let Ok(value) = http::HeaderValue::try_from(self.location) else {
      let mut resp = http::Response::new(TakoBody::from(
        "redirect location contains invalid header characters",
      ));
      *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
      return resp;
    };
    (self.status, [(LOCATION, value)], ()).into_response()
  }
}

/// Shorthand for a 302 Found redirect.
pub fn found(location: impl Into<String>) -> Redirect {
  Redirect::found(location)
}

/// Shorthand for a 303 See Other redirect.
pub fn see_other(location: impl Into<String>) -> Redirect {
  Redirect::see_other(location)
}

/// Shorthand for a 307 Temporary Redirect.
pub fn temporary(location: impl Into<String>) -> Redirect {
  Redirect::temporary(location)
}

/// Shorthand for a 301 Moved Permanently.
pub fn permanent_moved(location: impl Into<String>) -> Redirect {
  Redirect::permanent_moved(location)
}

/// Shorthand for a 308 Permanent Redirect.
pub fn permanent(location: impl Into<String>) -> Redirect {
  Redirect::permanent(location)
}

/// The host that `req` names, without its port: that of its URI, where HTTP/2 puts it, else that
/// of its `Host` header. An authority with credentials names none.
fn requested_host(req: &Request) -> Option<String> {
  let authority = match req.uri().authority() {
    Some(authority) => authority.clone(),
    None => req
      .headers()
      .get(HOST)?
      .to_str()
      .ok()?
      .trim()
      .parse()
      .ok()?,
  };
  let host = authority.host();
  (!host.is_empty() && !authority.as_str().contains('@')).then(|| host.to_owned())
}

/// A router that 308-redirects every request to the same host on `https_port`; a missing or
/// invalid host gets 400. On a public listener prefer [`http_to_https_router_with_allowed_hosts`].
///
/// # Examples
///
/// ```rust,no_run
/// use tako::redirect::http_to_https_router;
///
/// let port_80_router = http_to_https_router(443);
/// ```
pub fn http_to_https_router(https_port: u16) -> crate::router::Router {
  http_to_https_router_inner(https_port, Vec::new())
}

/// [`http_to_https_router`] that answers 421 to hosts outside `allowed_hosts` (any case),
/// so a forged `Host` cannot get an attacker's URL cached as the redirect.
pub fn http_to_https_router_with_allowed_hosts(
  https_port: u16,
  allowed_hosts: impl IntoIterator<Item = impl Into<String>>,
) -> crate::router::Router {
  let allowed: Vec<String> = allowed_hosts
    .into_iter()
    .map(|s| s.into().to_ascii_lowercase())
    .collect();
  http_to_https_router_inner(https_port, allowed)
}

fn http_to_https_router_inner(
  https_port: u16,
  allowed_hosts: Vec<String>,
) -> crate::router::Router {
  let allowed = std::sync::Arc::new(allowed_hosts);
  let mut router = crate::router::Router::new();
  router.fallback(async move |req: Request| {
    let Some(host) = requested_host(&req) else {
      return http::Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .body(TakoBody::from("invalid Host header"))
        .expect("static 400 response is well-formed");
    };
    if !allowed.is_empty() && !allowed.contains(&host.to_ascii_lowercase()) {
      return http::Response::builder()
        .status(StatusCode::MISDIRECTED_REQUEST)
        .body(TakoBody::from("host not allowed"))
        .expect("static 421 response is well-formed");
    }
    let path_and_query = req
      .uri()
      .path_and_query()
      .map_or("/", http::uri::PathAndQuery::as_str);
    let location = if https_port == 443 {
      format!("https://{host}{path_and_query}")
    } else {
      format!("https://{host}:{https_port}{path_and_query}")
    };
    Redirect::permanent(location).into_response()
  });
  router
}
