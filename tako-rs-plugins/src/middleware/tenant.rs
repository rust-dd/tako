//! Extracts a validated tenant id into the [`Tenant`] extension; with `require(true)`, requests
//! without one get 400.

use std::future::Future;
use std::pin::Pin;

use futures_util::FutureExt;
use http::HeaderName;
use http::StatusCode;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::IntoMiddleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Step;
use tako_rs_core::middleware::Storable;
use tako_rs_core::middleware::from_hook;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;
use tako_rs_extractors::uri_parts::Host;

/// Decoded tenant identifier inserted into request extensions.
#[derive(Debug, Clone)]
pub struct Tenant(pub String);

enum TenantStrategy {
  Header(HeaderName),
  Subdomain,
  /// Zero-based path segment index (e.g. `1` selects `acme` in `/t/acme/...`).
  PathPrefix(usize),
  Custom(TenantCustomFn),
}

/// Closure that extracts a tenant identifier from the request.
pub type TenantCustomFn = Box<dyn Fn(&Request) -> Option<String> + Send + Sync + 'static>;

pub struct TenantMiddleware {
  strategy: TenantStrategy,
  required: bool,
}

impl TenantMiddleware {
  /// The value is trimmed; an empty one counts as missing.
  pub fn from_header(name: HeaderName) -> Self {
    Self {
      strategy: TenantStrategy::Header(name),
      required: false,
    }
  }

  /// The first DNS label from [`Host`], lowercased; IP literals and single labels yield none.
  /// Uses the same authority validation and trusted-proxy configuration as that extractor.
  pub fn from_subdomain() -> Self {
    Self {
      strategy: TenantStrategy::Subdomain,
      required: false,
    }
  }

  /// Zero-based index over the non-empty path segments.
  pub fn from_path_segment(index: usize) -> Self {
    Self {
      strategy: TenantStrategy::PathPrefix(index),
      required: false,
    }
  }

  pub fn custom<F>(f: F) -> Self
  where
    F: Fn(&Request) -> Option<String> + Send + Sync + 'static,
  {
    Self {
      strategy: TenantStrategy::Custom(Box::new(f)),
      required: false,
    }
  }

  /// When set, requests without a tenant identifier are rejected with 400.
  pub fn require(mut self, required: bool) -> Self {
    self.required = required;
    self
  }
}

fn extract_subdomain(host: &str) -> Option<String> {
  let authority = host.parse::<http::uri::Authority>().ok()?;
  let host = authority.host();
  if host
    .trim_matches(['[', ']'])
    .parse::<std::net::IpAddr>()
    .is_ok()
  {
    return None;
  }
  let mut labels = host.split('.');
  let first = labels.next()?;
  // A lone label is the whole host, not a subdomain.
  labels.next()?;
  if first.is_empty() {
    return None;
  }
  Some(first.to_ascii_lowercase())
}

fn extract_path_segment(path: &str, index: usize) -> Option<String> {
  path
    .split('/')
    .filter(|s| !s.is_empty())
    .nth(index)
    .map(str::to_string)
}

/// At most 64 bytes of ASCII alphanumerics and `_-.`, never `.` or `..`: tenant ids flow into
/// file paths, database keys and metric labels.
fn is_valid_tenant_id(id: &str) -> bool {
  const MAX_LEN: usize = 64;
  if id.is_empty() || id.len() > MAX_LEN {
    return false;
  }
  if id == "." || id == ".." {
    return false;
  }
  id.bytes()
    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// The middleware as a hook, which needs request entries only for a host, whose trusted proxies
/// are state, or a closure (`ANY`).
struct Layer<const ANY: bool>(TenantMiddleware);

impl<const ANY: bool> Layer<ANY> {
  fn tenant(&self, req: &mut Request) -> Option<String> {
    let id = match &self.0.strategy {
      TenantStrategy::Header(name) => {
        let id = req.headers().get(name)?.to_str().ok()?.trim();
        return is_valid_tenant_id(id).then(|| id.to_owned());
      }
      // `Host` is ready on its first poll.
      TenantStrategy::Subdomain => {
        let Host(host) = Host::from_request(req).now_or_never()?.ok()?;
        extract_subdomain(&host)
      }
      TenantStrategy::PathPrefix(index) => extract_path_segment(req.uri().path(), *index),
      TenantStrategy::Custom(tenant) => tenant(req),
    };
    id.filter(|id| is_valid_tenant_id(id))
  }
}

impl<M: Mode, const ANY: bool> Hook<M> for Layer<ANY> {
  type Carry = ();

  const ENTRIES: Entries = if ANY { Entries::ALL } else { Entries::NONE };

  fn before(&self, req: &mut Request) -> Result<(), Response> {
    if let Some(tenant) = self.tenant(req) {
      req.extensions_mut().insert(Tenant(tenant));
    } else if self.0.required {
      let mut response = Response::new(TakoBody::from("missing tenant identifier"));
      *response.status_mut() = StatusCode::BAD_REQUEST;
      return Err(response);
    }
    Ok(())
  }

  fn after(&self, (): (), response: Response) -> After<M> {
    After::Ready(response)
  }
}

impl<M: Mode> Storable<M> for TenantMiddleware {
  fn into_step(self) -> Step<M> {
    match self.strategy {
      TenantStrategy::Header(_) | TenantStrategy::PathPrefix(_) => Step::hook(Layer::<false>(self)),
      TenantStrategy::Subdomain | TenantStrategy::Custom(_) => Step::hook(Layer::<true>(self)),
    }
  }
}

impl IntoMiddleware for TenantMiddleware {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    from_hook(Layer::<true>(self))
  }
}
