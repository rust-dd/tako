//! The request and response types of handlers.
//!
//! ```rust
//! use tako::types::{Request, Response};
//!
//! async fn handler(req: Request) -> Response {
//!     Response::new(tako::body::TakoBody::from(req.uri().path().to_owned()))
//! }
//! ```

use std::sync::Arc;

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;

use crate::body::TakoBody;
use crate::middleware::Next;
use crate::router::Mode;
use crate::router::Shared;

/// A request and its body.
pub type Request = http::Request<TakoBody>;

/// A response and its body.
pub type Response = http::Response<TakoBody>;

/// The boxed form of `TakoBody`: `Send` but not `Sync`, so stream sources need not be `Sync`.
#[doc(hidden)]
pub type BoxBody = UnsyncBoxBody<Bytes, BoxError>;

/// The error type of `TakoBody` frames.
#[doc(hidden)]
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[doc(hidden)]
pub type BoxMiddleware<M = Shared> =
  Arc<dyn Fn(Request, Next<M>) -> <M as Mode>::BoxFuture + Send + Sync>;

#[cfg(feature = "ahash")]
#[doc(hidden)]
pub type BuildHasher = ahash::RandomState;

#[cfg(not(feature = "ahash"))]
#[doc(hidden)]
pub type BuildHasher = std::collections::hash_map::RandomState;
