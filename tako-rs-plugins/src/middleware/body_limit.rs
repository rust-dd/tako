//! Request body limits: oversized `Content-Length` is rejected with 413 up front, and the
//! body is capped while it streams.
//!
//! # Examples
//!
//! ```rust
//! use tako::middleware::body_limit::BodyLimit;
//! use tako::router::Router;
//!
//! // Static 1MB limit for all requests
//! let limit = BodyLimit::new(1024 * 1024);
//! let router = Router::new();
//! router.wrap(limit);
//!
//! // Dynamic limit based on request properties
//! let dynamic = BodyLimit::with_dynamic_limit(|req| {
//!     if req.uri().path().starts_with("/upload") {
//!         50 * 1024 * 1024 // 50MB for uploads
//!     } else {
//!         1024 * 1024 // 1MB for other requests
//!     }
//! });
//! ```

use std::future::Future;
use std::pin::Pin;

use http::StatusCode;
use http::header::CONTENT_LENGTH;
use http_body_util::Limited;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::IntoMiddleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Step;
use tako_rs_core::middleware::Storable;
use tako_rs_core::middleware::from_hook;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

/// Limits are in bytes.
///
/// # Examples
///
/// ```rust
/// use tako::middleware::body_limit::BodyLimit;
/// use tako::types::Request;
///
/// // Simple static limit
/// let static_limit = BodyLimit::new(1024 * 1024); // 1MB
///
/// // Dynamic limit based on endpoint
/// let dynamic_limit = BodyLimit::with_dynamic_limit(|req| {
///     match req.uri().path() {
///         "/api/upload" => 10 * 1024 * 1024, // 10MB for uploads
///         "/api/data" => 5 * 1024 * 1024,    // 5MB for data
///         _ => 1024 * 1024,                  // 1MB default
///     }
/// });
/// ```
pub struct BodyLimit<F = fn(&Request) -> usize>
where
  F: Fn(&Request) -> usize + Send + Sync + 'static,
{
  limit: Limit<F>,
}

enum Limit<F> {
  Static(usize),
  Dynamic(F),
}

impl BodyLimit<fn(&Request) -> usize> {
  pub fn new(limit: usize) -> Self {
    Self {
      limit: Limit::Static(limit),
    }
  }
}

impl<F> BodyLimit<F>
where
  F: Fn(&Request) -> usize + Send + Sync + 'static,
{
  pub fn with_dynamic_limit(f: F) -> Self {
    Self {
      limit: Limit::Dynamic(f),
    }
  }
}

/// The limit as a hook, which needs every request entry only for a closure (`ANY`).
struct Layer<F, const ANY: bool>(Limit<F>);

impl<F, M: Mode, const ANY: bool> Hook<M> for Layer<F, ANY>
where
  F: Fn(&Request) -> usize + Send + Sync + 'static,
{
  type Carry = ();

  const ENTRIES: Entries = if ANY { Entries::ALL } else { Entries::NONE };

  fn before(&self, req: &mut Request) -> Result<(), Response> {
    let limit = match &self.0 {
      Limit::Static(limit) => *limit,
      Limit::Dynamic(limit) => limit(req),
    };
    let declared = (req.headers().get(CONTENT_LENGTH))
      .and_then(|value| value.to_str().ok())
      .and_then(|value| value.parse::<usize>().ok());
    if declared.is_some_and(|declared| declared > limit) {
      return Err((StatusCode::PAYLOAD_TOO_LARGE, "Body exceeds allowed size").into_response());
    }
    let body = std::mem::take(req.body_mut());
    *req.body_mut() = cap(body, limit);
    Ok(())
  }

  fn after(&self, (): (), response: Response) -> After<M> {
    After::Ready(response)
  }
}

/// Reads past `limit` fail with `LengthLimitError`; handlers can downcast it to answer 413.
fn cap(mut body: TakoBody, limit: usize) -> TakoBody {
  match body.take_buffered() {
    Some(data) if data.len() <= limit => TakoBody::from(data),
    Some(data) => TakoBody::new(Limited::new(TakoBody::from(data), limit)),
    None => TakoBody::new(Limited::new(body, limit)),
  }
}

impl<F, M: Mode> Storable<M> for BodyLimit<F>
where
  F: Fn(&Request) -> usize + Send + Sync + 'static,
{
  fn into_step(self) -> Step<M> {
    match self.limit {
      Limit::Static(_) => Step::hook(Layer::<F, false>(self.limit)),
      Limit::Dynamic(_) => Step::hook(Layer::<F, true>(self.limit)),
    }
  }
}

impl<F> IntoMiddleware for BodyLimit<F>
where
  F: Fn(&Request) -> usize + Send + Sync + 'static,
{
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    from_hook(Layer::<F, true>(self.limit))
  }
}
