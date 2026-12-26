//! Propagates the inbound request id or generates one, exposing it as a [`RequestIdValue`]
//! extension and echoing it in the response header.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use http::HeaderName;
use http::HeaderValue;
use tako_rs_core::extractors::Entries;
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

/// A request ID value that can be extracted from request extensions.
#[derive(Debug, Clone)]
pub struct RequestIdValue(pub Arc<str>);

/// # Examples
///
/// ```rust
/// use tako::middleware::request_id::RequestId;
/// use tako::router::Router;
///
/// // Default: uses X-Request-ID header with UUID v4
/// let router = Router::new();
/// router.wrap(RequestId::new());
///
/// // Custom header name
/// let custom = RequestId::new().header_name("X-Correlation-ID");
/// ```
pub struct RequestId {
  header: HeaderName,
  generator: Box<dyn Fn() -> Arc<str> + Send + Sync + 'static>,
}

impl Default for RequestId {
  fn default() -> Self {
    Self::new()
  }
}

impl RequestId {
  /// Uses the `X-Request-ID` header and UUID v4 ids.
  pub fn new() -> Self {
    Self {
      header: HeaderName::from_static("x-request-id"),
      generator: Box::new(uuid_text),
    }
  }

  /// Panics if `name` is not a valid header name.
  pub fn header_name(mut self, name: &'static str) -> Self {
    self.header = HeaderName::from_bytes(name.as_bytes()).expect("valid request ID header name");
    self
  }

  /// Generated ids that are not valid header values are not echoed in the response.
  pub fn generator(mut self, f: impl Fn() -> String + Send + Sync + 'static) -> Self {
    self.generator = Box::new(move || f().into());
    self
  }
}

/// Read from the system for each id: bytes kept in the process would repeat after a fork.
fn uuid_text() -> Arc<str> {
  let mut text = [0; uuid::fmt::Hyphenated::LENGTH];
  Arc::from(&*uuid::Uuid::new_v4().hyphenated().encode_lower(&mut text))
}

impl<M: Mode> Hook<M> for RequestId {
  type Carry = Arc<str>;

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<Arc<str>, Response> {
    // The common CDN cap; keeps peers from pinning large ids into logs and headers.
    const MAX_INBOUND_LEN: usize = 256;
    let id = (req.headers().get(&self.header))
      .and_then(|value| value.to_str().ok())
      .filter(|id| !id.is_empty() && id.len() <= MAX_INBOUND_LEN)
      .map_or_else(|| (self.generator)(), Arc::from);
    req.extensions_mut().insert(RequestIdValue(Arc::clone(&id)));
    Ok(id)
  }

  fn after(&self, id: Arc<str>, mut response: Response) -> After<M> {
    if let Ok(value) = HeaderValue::from_str(&id) {
      response.headers_mut().insert(self.header.clone(), value);
    }
    After::Ready(response)
  }
}

impl<M: Mode> Storable<M> for RequestId {
  fn into_step(self) -> Step<M> {
    Step::hook(self)
  }
}

impl IntoMiddleware for RequestId {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    from_hook(self)
  }
}
