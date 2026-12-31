use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS;
use http::header::ACCESS_CONTROL_ALLOW_HEADERS;
use http::header::ACCESS_CONTROL_ALLOW_METHODS;
use http::header::ACCESS_CONTROL_ALLOW_ORIGIN;
use http::header::ACCESS_CONTROL_EXPOSE_HEADERS;
use http::header::ACCESS_CONTROL_MAX_AGE;
use http::header::ACCESS_CONTROL_REQUEST_HEADERS;
use http::header::ACCESS_CONTROL_REQUEST_METHOD;
use http::header::ORIGIN;
use http::header::VARY;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::config::Config;
use crate::per_thread::PerThreadValue;

const REQUEST_PRIVATE_NETWORK: HeaderName =
  HeaderName::from_static("access-control-request-private-network");
const ALLOW_PRIVATE_NETWORK: HeaderName =
  HeaderName::from_static("access-control-allow-private-network");

/// The hook a [`CorsPlugin`](super::CorsPlugin) registers.
pub struct CorsLayer {
  cfg: Config,
  /// The exact origins a request can send.
  origins: Vec<PerThreadValue>,
  methods: Option<HeaderValue>,
  /// `None` reflects the headers a preflight asks for.
  headers: Option<HeaderValue>,
  exposed: Option<PerThreadValue>,
  max_age: Option<HeaderValue>,
}

/// The `Access-Control-Allow-Origin` a request gets.
pub enum Origin {
  Refused,
  Any,
  /// An index into the exact origins.
  Listed(usize),
  Matched(Box<HeaderValue>),
}

fn joined<'a>(parts: impl Iterator<Item = &'a str>) -> Option<HeaderValue> {
  HeaderValue::from_str(&parts.collect::<Vec<_>>().join(",")).ok()
}

impl CorsLayer {
  pub(super) fn new(cfg: Config) -> Self {
    let headers = if !cfg.headers.is_empty() {
      joined(cfg.headers.iter().map(HeaderName::as_str))
    } else if cfg.allow_credentials {
      // Reflection lets a compromised origin probe any header on a credentialed endpoint.
      tracing::warn!(
        "CORS reflects `Access-Control-Request-Headers` while `allow_credentials=true` and no explicit `headers(...)` list is configured — set an explicit allow-list to harden the preflight policy",
      );
      None
    } else {
      Some(HeaderValue::from_static("*"))
    };
    Self {
      origins: (cfg.origins.iter())
        .map(|origin| origin.parse().expect("a prepared origin is ASCII"))
        .map(PerThreadValue::new)
        .collect(),
      methods: (!cfg.methods.is_empty())
        .then(|| joined(cfg.methods.iter().map(Method::as_str)))
        .flatten(),
      headers,
      exposed: (!cfg.exposed.is_empty())
        .then(|| joined(cfg.exposed.iter().map(HeaderName::as_str)))
        .flatten()
        .map(PerThreadValue::new),
      max_age: cfg.max_age_secs.map(HeaderValue::from),
      cfg,
    }
  }

  fn origin(&self, headers: &HeaderMap) -> Origin {
    if self.cfg.origins.is_empty() && self.cfg.origin_matchers.is_empty() {
      return Origin::Any;
    }
    let Some(origin) = headers.get(ORIGIN) else {
      return Origin::Refused;
    };
    let listed = (self.origins.iter()).position(|listed| listed.value() == origin);
    if let Some(index) = listed {
      return Origin::Listed(index);
    }
    // A non-ASCII origin matches nothing.
    match origin.to_str() {
      Ok(text) if self.cfg.origin_matchers.iter().any(|m| m.matches(text)) => {
        Origin::Matched(Box::new(origin.clone()))
      }
      _ => Origin::Refused,
    }
  }

  /// Allows `origin`; `false` when it is refused, whose response gets no CORS headers.
  fn allow(&self, origin: Origin, headers: &mut HeaderMap) -> bool {
    // `Config::prepared` keeps `*` away from credentials.
    if let Origin::Any = origin {
      headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
      return true;
    }
    // Also on a refusal, or a shared cache would give that response to an allowed origin.
    headers.append(VARY, HeaderValue::from_static("Origin"));
    let value = match origin {
      Origin::Any | Origin::Refused => return false,
      Origin::Listed(index) => self.origins[index].get(),
      Origin::Matched(origin) => *origin,
    };
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, value);
    true
  }

  fn allow_credentials(&self, headers: &mut HeaderMap) {
    if self.cfg.allow_credentials {
      let allowed = HeaderValue::from_static("true");
      headers.insert(ACCESS_CONTROL_ALLOW_CREDENTIALS, allowed);
    }
  }

  fn preflight(&self, request: &HeaderMap) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    if !self.allow(self.origin(request), headers) {
      return response;
    }
    if let Some(methods) = &self.methods {
      headers.insert(ACCESS_CONTROL_ALLOW_METHODS, methods.clone());
    }
    if let Some(allowed) = &self.headers {
      headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, allowed.clone());
    } else if let Some(asked) = request.get(ACCESS_CONTROL_REQUEST_HEADERS) {
      headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, asked.clone());
      let varies = HeaderValue::from_static("Access-Control-Request-Headers");
      headers.append(VARY, varies);
    }
    self.allow_credentials(headers);
    if let Some(max_age) = &self.max_age {
      headers.insert(ACCESS_CONTROL_MAX_AGE, max_age.clone());
    }
    let private_network = (request.get(REQUEST_PRIVATE_NETWORK))
      .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"true"));
    if self.cfg.allow_private_network && private_network {
      headers.insert(ALLOW_PRIVATE_NETWORK, HeaderValue::from_static("true"));
    }
    response
  }
}

impl<M: Mode> Hook<M> for CorsLayer {
  type Carry = Origin;

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<Origin, Response> {
    let headers = req.headers();
    // Only a real preflight (`Origin` plus `Access-Control-Request-Method`) is answered here;
    // other OPTIONS requests reach their handlers.
    if req.method() == Method::OPTIONS
      && headers.contains_key(ORIGIN)
      && headers.contains_key(ACCESS_CONTROL_REQUEST_METHOD)
    {
      return Err(self.preflight(headers));
    }
    Ok(self.origin(headers))
  }

  fn after(&self, origin: Origin, mut response: Response) -> After<M> {
    let headers = response.headers_mut();
    if self.allow(origin, headers) {
      self.allow_credentials(headers);
      if let Some(exposed) = &self.exposed {
        headers.insert(ACCESS_CONTROL_EXPOSE_HEADERS, exposed.get());
      }
    }
    After::Ready(response)
  }
}
