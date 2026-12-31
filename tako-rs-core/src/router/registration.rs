//! Route registration and HTTP-method builder shorthands.

use std::sync::Arc;

use http::Method;
use matchit::InsertError;

use super::Mode;
use super::Router;
use super::escapes::canonical_path;
use super::mounting::joined;
use crate::handler::BoxHandler;
use crate::handler::RouteHandler;
use crate::route::Route;

impl<M: Mode> Router<M> {
  /// Registers `handler` for `method` and `path`, whose `{name}` segments become parameters. A
  /// path without its leading slash gets one.
  ///
  /// # Panics
  ///
  /// If another route of `method` matches the same requests, or `path` is malformed.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::{router::Router, Method, responder::Responder, types::Request};
  ///
  /// async fn get_user(_req: Request) -> impl Responder {
  ///     "User details"
  /// }
  ///
  /// async fn create_user(_req: Request) -> impl Responder {
  ///     "User created"
  /// }
  ///
  /// let mut router = Router::new();
  /// router.route(Method::GET, "/users/{id}", get_user);
  /// router.route(Method::POST, "/users", create_user);
  /// router.route(Method::GET, "/health", || async { "OK" });
  /// ```
  #[track_caller]
  pub fn route<H, T>(&mut self, method: Method, path: &str, handler: H) -> Arc<Route<M>>
  where
    H: RouteHandler<T, M>,
  {
    let route = Arc::new(Route::new(
      self.prefixed(path),
      method,
      BoxHandler::from_handler::<H, T>(handler),
      None,
    ));

    self.add(route.clone());
    route
  }

  /// Files `route` under its method and path; panics if that path is taken or cannot be matched.
  #[track_caller]
  pub(super) fn add(&mut self, route: Arc<Route<M>>) {
    let listed = Arc::downgrade(&route);
    let (method, path) = (route.method.clone(), route.path.clone());
    self.has_escapes |= path.contains('%');
    let table = self.inner.get_or_default_mut(&method);
    match table.insert(&*path, route) {
      Ok(()) => self.routes.get_or_default_mut(&method).push(listed),
      Err(InsertError::Conflict { with }) if with == *path => {
        panic!("{method} {path} is registered twice")
      }
      Err(InsertError::Conflict { with }) => {
        panic!("cannot register {method} {path}: it matches the same requests as {with}")
      }
      Err(error) => panic!("cannot register {method} {path}: {error}"),
    }
  }

  /// `path` under the prefix of the scopes that are open, in the form that routes are filed under.
  pub(super) fn prefixed(&self, path: &str) -> String {
    let mut path = joined(self.pending_prefix.as_deref().unwrap_or_default(), path);
    if path.is_empty() || (self.pending_prefix.is_some() && !path.starts_with('/')) {
      path.insert(0, '/');
    }
    canonical_path(&path).into_owned()
  }

  /// Registers a `GET` route. Shorthand for [`Router::route`] with [`Method::GET`].
  #[inline]
  #[track_caller]
  pub fn get<H, T>(&mut self, path: &str, handler: H) -> Arc<Route<M>>
  where
    H: RouteHandler<T, M>,
  {
    self.route(Method::GET, path, handler)
  }

  /// Registers a `POST` route. Shorthand for [`Router::route`] with [`Method::POST`].
  #[inline]
  #[track_caller]
  pub fn post<H, T>(&mut self, path: &str, handler: H) -> Arc<Route<M>>
  where
    H: RouteHandler<T, M>,
  {
    self.route(Method::POST, path, handler)
  }

  /// Registers a `PUT` route. Shorthand for [`Router::route`] with [`Method::PUT`].
  #[inline]
  #[track_caller]
  pub fn put<H, T>(&mut self, path: &str, handler: H) -> Arc<Route<M>>
  where
    H: RouteHandler<T, M>,
  {
    self.route(Method::PUT, path, handler)
  }

  /// Registers a `DELETE` route. Shorthand for [`Router::route`] with [`Method::DELETE`].
  #[inline]
  #[track_caller]
  pub fn delete<H, T>(&mut self, path: &str, handler: H) -> Arc<Route<M>>
  where
    H: RouteHandler<T, M>,
  {
    self.route(Method::DELETE, path, handler)
  }

  /// Registers a `PATCH` route. Shorthand for [`Router::route`] with [`Method::PATCH`].
  #[inline]
  #[track_caller]
  pub fn patch<H, T>(&mut self, path: &str, handler: H) -> Arc<Route<M>>
  where
    H: RouteHandler<T, M>,
  {
    self.route(Method::PATCH, path, handler)
  }

  /// Registers a `HEAD` route. Shorthand for [`Router::route`] with [`Method::HEAD`].
  #[inline]
  #[track_caller]
  pub fn head<H, T>(&mut self, path: &str, handler: H) -> Arc<Route<M>>
  where
    H: RouteHandler<T, M>,
  {
    self.route(Method::HEAD, path, handler)
  }

  /// Registers an `OPTIONS` route. Shorthand for [`Router::route`] with [`Method::OPTIONS`].
  #[inline]
  #[track_caller]
  pub fn options<H, T>(&mut self, path: &str, handler: H) -> Arc<Route<M>>
  where
    H: RouteHandler<T, M>,
  {
    self.route(Method::OPTIONS, path, handler)
  }

  /// [`Router::route`], plus a 307 redirect to `path` for requests with the other trailing
  /// slash; it panics for `/` too.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::{router::Router, Method, responder::Responder, types::Request};
  ///
  /// async fn api_handler(_req: Request) -> impl Responder {
  ///     "API endpoint"
  /// }
  ///
  /// let mut router = Router::new();
  /// // Both "/api" and "/api/" will redirect to the canonical form
  /// router.route_with_tsr(Method::GET, "/api", api_handler);
  /// ```
  #[track_caller]
  pub fn route_with_tsr<H, T>(&mut self, method: Method, path: &str, handler: H) -> Arc<Route<M>>
  where
    H: RouteHandler<T, M>,
  {
    let path = self.prefixed(path);
    assert!(path != "/", "Cannot route with TSR for root path");

    let route = Arc::new(Route::new(
      path,
      method,
      BoxHandler::from_handler::<H, T>(handler),
      Some(true),
    ));

    self.add(route.clone());
    route
  }
}
