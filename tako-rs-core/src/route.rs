//! The [`Route`] that router registration returns, for configuring that one route.
//!
//! # Examples
//!
//! ```rust,no_run
//! use tako::{router::Router, types::Request};
//! use http::Method;
//!
//! async fn user_handler(_req: Request) -> &'static str {
//!   "user profile"
//! }
//!
//! let mut router = Router::new();
//! router
//!   .route(Method::GET, "/users/{id}", user_handler)
//!   .timeout(std::time::Duration::from_secs(5));
//! ```

mod builder;
mod def;
#[cfg(any(feature = "utoipa", feature = "vespera"))]
mod openapi;

pub use def::Route;
