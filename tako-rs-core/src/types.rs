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

#[doc(hidden)]
pub use tako_rs_io::types::BoxBody;
#[doc(hidden)]
pub use tako_rs_io::types::BoxError;
pub use tako_rs_io::types::Request;
pub use tako_rs_io::types::Response;

use crate::middleware::Next;
use crate::router::Mode;
use crate::router::Shared;

#[doc(hidden)]
pub type BoxMiddleware<M = Shared> =
  Arc<dyn Fn(Request, Next<M>) -> <M as Mode>::BoxFuture + Send + Sync>;

#[cfg(feature = "ahash")]
#[doc(hidden)]
pub type BuildHasher = ahash::RandomState;

#[cfg(not(feature = "ahash"))]
#[doc(hidden)]
pub type BuildHasher = std::collections::hash_map::RandomState;
