//! The [`Router`], which matches requests to routes and runs them through middleware.
//!
//! # Examples
//!
//! ```rust
//! use tako::{router::Router, Method, responder::Responder, types::Request};
//!
//! async fn hello(_req: Request) -> impl Responder {
//!     "Hello, World!"
//! }
//!
//! async fn user_handler(_req: Request) -> impl Responder {
//!     "User profile"
//! }
//!
//! let mut router = Router::new();
//! router.route(Method::GET, "/", hello);
//! router.route(Method::GET, "/users/{id}", user_handler);
//!
//! // Add global middleware
//! router.middleware(async |req, next| {
//!     println!("Processing request to: {}", req.uri());
//!     next.run(req).await
//! });
//! ```

mod buffering;
pub(crate) mod chain;
mod definition;
mod dispatch;
mod escapes;
mod fast_path;
mod guarded;
mod introspection;
mod layers;
mod locality;
mod method_map;
mod mode;
mod mounting;
mod observe;
#[cfg(all(test, feature = "plugins"))]
mod plugin_tests;
mod plugins;
mod registration;
#[cfg(feature = "signals")]
mod request_signals;
mod state;
mod timeout;
mod unmatched;

pub(crate) use buffering::Buffering;
pub(crate) use chain::Chain;
pub use definition::Router;
pub(crate) use dispatch::drop_forbidden;
pub(crate) use dispatch::empty_status_response;
#[doc(hidden)]
pub use dispatch::is_bodiless;
#[doc(hidden)]
pub use escapes::canonical_path;
pub(crate) use fast_path::Dispatch;
pub(crate) use guarded::Guard;
pub(crate) use guarded::Guarded;
pub use layers::ErrorHandler;
pub use layers::ErrorHandlerWithParts;
pub use locality::Locality;
#[doc(hidden)]
pub use mode::AnyRouter;
pub use mode::Local;
#[doc(hidden)]
pub use mode::MaybeSend;
pub use mode::Mode;
pub use mode::ModeCall;
pub(crate) use mode::Responding;
pub use mode::Shared;
pub use mounting::TAKO_ROUTES;
pub use observe::Completed;
pub use observe::EndedStream;
pub use observe::Outcome;
