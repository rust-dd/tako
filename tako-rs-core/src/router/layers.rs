//! Global middleware, fallbacks, timeouts, and error-handler wiring.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::IntoBoxFuture;
use super::Mode;
use super::Router;
use crate::budget::Budget;
use crate::budget::MemoryBudget;
use crate::extractors::body::BodyLimit;
use crate::extractors::body::BodyPace;
use crate::handler::BoxHandler;
use crate::handler::RouteHandler;
use crate::middleware::Hook;
use crate::middleware::Next;
use crate::middleware::Step;
use crate::middleware::Storable;
use crate::responder::Responder;
use crate::types::Request;
use crate::types::Response;

/// Response rewriter set by [`Router::error_handler`] and [`Router::client_error_handler`].
pub type ErrorHandler = Arc<dyn Fn(Response) -> Response + Send + Sync + 'static>;

/// Error formatter with access to request metadata, invoked for 4xx and 5xx.
pub type ErrorHandlerWithParts =
  Arc<dyn Fn(&http::request::Parts, Response) -> Response + Send + Sync>;

impl<M: Mode> Router<M> {
  /// Installs a request-aware formatter for client and server error responses.
  /// Request metadata is cloned only when this handler is configured.
  pub fn error_handler_with_parts(
    &mut self,
    handler: impl Fn(&http::request::Parts, Response) -> Response + Send + Sync + 'static,
  ) -> &mut Self {
    self.error_handler_with_parts = Some(Arc::new(handler));
    self
  }

  /// Sets the aggregate body cap for buffered extractors, including unary gRPC,
  /// GraphQL and typed multipart (default: 2 MiB). Protocol-specific caps still apply.
  pub fn body_limit(&mut self, bytes: usize) -> &mut Self {
    self.buffering.limit = Some(BodyLimit(Some(bytes)));
    self
  }

  /// Disables the shared buffering cap; extractor-specific and streaming limits remain.
  pub fn disable_body_limit(&mut self) -> &mut Self {
    self.buffering.limit = Some(BodyLimit(None));
    self
  }

  /// Puts `budget` in place of [`MemoryPool::process`](crate::budget::MemoryPool::process) for
  /// the bodies and WebSocket messages of this router's routes.
  pub fn memory_budget(&mut self, budget: impl Budget) -> &mut Self {
    self.buffering.set_budget(MemoryBudget::new(budget));
    self
  }

  /// Sets how slowly clients may send the bodies that extractors buffer.
  pub fn body_pace(&mut self, pace: BodyPace) -> &mut Self {
    self.buffering.pace = Some(pace);
    self
  }

  /// Status for timed-out requests when no [`Router::timeout_fallback`] is set (default: 504).
  pub fn timeout_status(&mut self, status: http::StatusCode) -> &mut Self {
    self.timeout_status = status;
    self
  }

  /// Adds middleware with a mutable receiver for chaining builder methods.
  pub fn layer<F, Fut, R>(&mut self, f: F) -> &mut Self
  where
    F: FnOnce(Request, Next<M>) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = R> + IntoBoxFuture<M>,
    R: Responder + 'static,
  {
    self.middleware(f);
    self
  }

  /// Adds middleware that runs, in registration order, before every route's own middleware.
  /// Takes `&self` so plugins can register it during setup; [`Router::layer`] chains instead.
  /// The closure is cloned for every request, so keep a large capture in an `Arc`.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::{StatusCode, responder::Responder, router::Router};
  ///
  /// let mut router = Router::new();
  ///
  /// // Logging middleware
  /// router.middleware(async |req, next| {
  ///     println!("Request: {} {}", req.method(), req.uri());
  ///     let response = next.run(req).await;
  ///     println!("Response: {}", response.status());
  ///     response
  /// });
  ///
  /// // Authentication middleware
  /// router.middleware(async |req, next| {
  ///     if req.headers().contains_key("authorization") {
  ///         next.run(req).await
  ///     } else {
  ///         (StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
  ///     }
  /// });
  /// ```
  pub fn middleware<F, Fut, R>(&self, f: F) -> &Self
  where
    F: FnOnce(Request, Next<M>) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = R> + IntoBoxFuture<M>,
    R: Responder + 'static,
  {
    self.push_middleware(Step::closure(f))
  }

  /// Adds a named [`Middleware`](crate::middleware::Middleware), as [`Router::middleware`]
  /// adds a closure.
  pub fn wrap<W: Storable<M>>(&self, middleware: W) -> &Self {
    self.push_middleware(middleware.into_step())
  }

  /// Adds a [`Hook`], which runs in the order middleware does, without a boxed future.
  pub fn hook<H: Hook<M>>(&self, hook: H) -> &Self {
    self.push_middleware(Step::hook(hook))
  }

  fn push_middleware(&self, mw: Step<M>) -> &Self {
    // `rcu` retries on a concurrent update, so no registration is lost.
    self.middlewares.rcu(move |current| {
      let mut next = Vec::with_capacity(current.len() + 1);
      next.extend(current.iter().cloned());
      next.push(mw.clone());
      Arc::new(next)
    });
    self.middleware_version.bump();
    self.has_global_middleware.store(true, Ordering::Release);
    self
  }

  /// Handles requests whose path matches no route, behind the global middleware.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::{router::Router, Method, responder::Responder, types::Request};
  ///
  /// async fn not_found(_req: Request) -> impl Responder { "Not Found" }
  ///
  /// let mut router = Router::new();
  /// router.route(Method::GET, "/", || async { "Hello" });
  /// router.fallback(not_found);
  /// ```
  pub fn fallback<F, Fut, R>(&mut self, handler: F) -> &mut Self
  where
    F: FnOnce(Request) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = R> + 'static,
    R: Responder + 'static,
    F: RouteHandler<(Request,), M>,
  {
    self.fallback = Some(BoxHandler::from_handler::<F, (Request,)>(handler));
    self
  }

  /// [`Router::fallback`] for handlers that take extractors; `fallback` infers types more easily.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::{router::Router, responder::Responder, extractors::{path::Path, query::Query}};
  ///
  /// #[derive(serde::Deserialize)]
  /// struct Q { q: Option<String> }
  ///
  /// async fn fallback_with_q(Path(_p): Path<String>, Query(_q): Query<Q>) -> impl Responder {
  ///     "Not Found"
  /// }
  ///
  /// let mut router = Router::new();
  /// router.fallback_with_extractors(fallback_with_q);
  /// ```
  pub fn fallback_with_extractors<H, T>(&mut self, handler: H) -> &mut Self
  where
    H: RouteHandler<T, M>,
  {
    self.fallback = Some(BoxHandler::from_handler::<H, T>(handler));
    self
  }

  /// Timeout for routes without their own [`Route::timeout`](crate::route::Route::timeout),
  /// counted from a request's first wait; [`Router::timeout_status`] answers late ones.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::router::Router;
  /// use std::time::Duration;
  ///
  /// let mut router = Router::new();
  /// router.timeout(Duration::from_secs(30));
  /// ```
  pub fn timeout(&mut self, duration: Duration) -> &mut Self {
    self.timeout = Some(duration);
    self
  }

  /// Answers timed-out requests; the handler gets a copy of the request without its body.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::{router::Router, responder::Responder, types::Request};
  /// use std::time::Duration;
  ///
  /// async fn timeout_handler(_req: Request) -> impl Responder {
  ///     "Request took too long"
  /// }
  ///
  /// let mut router = Router::new();
  /// router.timeout(Duration::from_secs(30));
  /// router.timeout_fallback(timeout_handler);
  /// ```
  pub fn timeout_fallback<F, Fut, R>(&mut self, handler: F) -> &mut Self
  where
    F: FnOnce(Request) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = R> + 'static,
    R: Responder + 'static,
    F: RouteHandler<(Request,), M>,
  {
    self.timeout_fallback = Some(BoxHandler::from_handler::<F, (Request,)>(handler));
    self
  }

  /// Rewrites every 5xx response, for example into JSON.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::router::Router;
  /// use tako::body::TakoBody;
  ///
  /// let mut router = Router::new();
  /// router.error_handler(|resp| {
  ///     let status = resp.status();
  ///     let body = format!(r#"{{"error": "{}"}}"#, status.canonical_reason().unwrap_or("Unknown"));
  ///     let mut res = http::Response::new(TakoBody::from(body));
  ///     *res.status_mut() = status;
  ///     res.headers_mut().insert(
  ///         http::header::CONTENT_TYPE,
  ///         http::HeaderValue::from_static("application/json"),
  ///     );
  ///     res
  /// });
  /// ```
  pub fn error_handler(
    &mut self,
    handler: impl Fn(Response) -> Response + Send + Sync + 'static,
  ) -> &mut Self {
    self.error_handler = Some(Arc::new(handler));
    self
  }

  /// Rewrites every 4xx response, as [`Router::error_handler`] does for 5xx.
  pub fn client_error_handler(
    &mut self,
    handler: impl Fn(Response) -> Response + Send + Sync + 'static,
  ) -> &mut Self {
    self.client_error_handler = Some(Arc::new(handler));
    self
  }

  /// Installs [`default_problem_responder`](crate::problem::default_problem_responder) as both
  /// the 4xx and the 5xx handler.
  pub fn use_problem_json(&mut self) -> &mut Self {
    let h: ErrorHandler = Arc::new(crate::problem::default_problem_responder);
    self.error_handler = Some(h.clone());
    self.client_error_handler = Some(h);
    self
  }
}
