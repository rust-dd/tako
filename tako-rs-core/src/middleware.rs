//! [`Next`], the rest of a middleware chain, the [`Middleware`] trait for named middleware,
//! and the [`IntoMiddleware`] conversion.
//!
//! # Examples
//!
//! ```rust
//! use tako::{middleware::Next, types::{Request, Response}};
//! use std::{pin::Pin, future::Future};
//!
//! async fn middleware(req: Request, next: Next) -> Response {
//!     // Your logic here
//!     next.run(req).await
//! }
//! ```

#[cfg(feature = "local-router")]
mod local;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::future::Either;
use http::StatusCode;

use crate::handler::BoxHandler;
use crate::handler::HandlerFuture;
use crate::router::Chain;
use crate::router::Mode;
use crate::router::Shared;
use crate::router::empty_status_response;
use crate::types::BoxMiddleware;
use crate::types::Request;
use crate::types::Response;

/// Converts a configured value into a middleware closure for `Router::middleware`.
///
/// # Examples
///
/// ```rust
/// use tako::middleware::{IntoMiddleware, Next};
/// use tako::types::{Request, Response};
/// use std::{pin::Pin, future::Future};
///
/// struct LoggingMiddleware;
///
/// impl IntoMiddleware for LoggingMiddleware {
///     fn into_middleware(
///         self,
///     ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
///     + Clone + Send + Sync + 'static {
///         |req, next| {
///             Box::pin(async move {
///                 println!("Request: {}", req.uri());
///                 next.run(req).await
///             })
///         }
///     }
/// }
/// ```
#[doc(alias = "middleware")]
pub trait IntoMiddleware {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static;
}

/// Middleware written once for routers of every mode; register it with `Router::wrap`.
///
/// The future must not borrow `self`: clone what it needs first.
///
/// # Examples
///
/// ```rust
/// use std::future::Future;
/// use tako::middleware::{Middleware, Next};
/// use tako::router::{Mode, Router};
/// use tako::types::{Request, Response};
///
/// struct Tag(&'static str);
///
/// impl<M: Mode> Middleware<M> for Tag {
///     fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
///         let tag = self.0;
///         async move {
///             let mut response = next.run(req).await;
///             response.headers_mut().insert("x-tag", tag.parse().unwrap());
///             response
///         }
///     }
/// }
///
/// let router = Router::new();
/// router.wrap(Tag("v1"));
/// ```
pub trait Middleware<M: Mode = Shared>: Send + Sync + 'static {
  #[cfg(not(feature = "local-router"))]
  fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + Send + 'static;

  /// Only a shared router needs the future to be `Send`.
  #[cfg(feature = "local-router")]
  fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static;
}

/// What `Router::wrap` takes: a [`Middleware`], whose futures must be `Send` on a shared
/// router, or a configuration that builds one.
pub trait Storable<M: Mode> {
  #[doc(hidden)]
  fn into_boxed(self) -> BoxMiddleware<M>;
}

#[cfg(not(feature = "local-router"))]
impl<W: Middleware<Shared>> Storable<Shared> for W {
  fn into_boxed(self) -> BoxMiddleware<Shared> {
    Arc::new(
      move |req, next| -> Pin<Box<dyn Future<Output = Response> + Send>> {
        Box::pin(self.call(req, next))
      },
    )
  }
}

#[cfg(not(feature = "local-router"))]
impl<W: Middleware<Shared>> IntoMiddleware for W {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    let middleware = Arc::new(self);
    move |req, next| -> Pin<Box<dyn Future<Output = Response> + Send>> {
      Box::pin(middleware.call(req, next))
    }
  }
}

/// The rest of the chain; `next.run(req)` runs the remaining middleware, then the handler.
#[doc(alias = "next")]
pub struct Next<M: Mode = Shared> {
  /// Usually the worker thread's own copy, so cloning it touches no counter other cores use.
  pub(crate) chain: Arc<Chain<M>>,
  /// Position in the chain's middleware.
  pub(crate) index: usize,
  /// Runs instead of the chain's endpoint, as for the router's own redirects and 404s.
  pub(crate) endpoint: Option<BoxHandler<M>>,
}

impl<M: Mode> std::fmt::Debug for Next<M> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Next")
      .field(
        "middlewares_remaining",
        &self.chain.middlewares.len().saturating_sub(self.index),
      )
      .finish_non_exhaustive()
  }
}

impl<M: Mode> Clone for Next<M> {
  fn clone(&self) -> Self {
    Self {
      chain: Arc::clone(&self.chain),
      index: self.index,
      endpoint: self.endpoint.clone(),
    }
  }
}

impl<M: Mode> Next<M> {
  /// Executes the next middleware or endpoint in the chain.
  pub async fn run(self, req: Request) -> Response {
    match self.start(req) {
      Either::Left(middleware) => middleware.await,
      Either::Right(endpoint) => endpoint.await,
    }
  }

  /// Starts the next step outside `run`'s future, so that future keeps no copy of its locals.
  fn start(self, req: Request) -> Either<M::BoxFuture, HandlerFuture<M::Kind>> {
    let Self {
      chain,
      index,
      endpoint,
    } = self;
    if let Some(mw) = chain.middlewares.get(index) {
      let next = Self {
        chain: Arc::clone(&chain),
        index: index + 1,
        endpoint,
      };
      return Either::Left(mw(req, next));
    }
    if let Some(endpoint) = endpoint.as_ref().or(chain.endpoint.as_ref()) {
      return Either::Right(endpoint.call(req));
    }
    tracing::error!("a middleware chain ran out without an endpoint");
    let response = empty_status_response(StatusCode::INTERNAL_SERVER_ERROR);
    Either::Right(HandlerFuture::sendable(std::future::ready(response)))
  }
}
