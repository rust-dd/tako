//! Router composition: macro mounting, prefix scoping, nesting, and merging.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::Mode;
use super::Router;
use crate::middleware::Step;

impl Router {
  /// Registers every route declared with `#[tako::route]`, `#[tako::get]` and the like, in
  /// link order (unspecified across crates); panics on a duplicate route like [`Router::route`].
  ///
  /// # Examples
  ///
  /// ```ignore
  /// use tako::{get, router::Router};
  ///
  /// #[get("/health")]
  /// async fn health() -> impl tako::responder::Responder { "ok" }
  ///
  /// let mut router = Router::new();
  /// router.mount_all();
  /// ```
  pub fn mount_all(&mut self) -> &mut Self {
    for register in TAKO_ROUTES {
      register(self);
    }
    self
  }

  /// [`Router::mount_all`] under `prefix`, minus its trailing `/`.
  ///
  /// # Examples
  ///
  /// ```ignore
  /// let mut router = Router::new();
  /// router.mount_all_into("/api"); // /users → /api/users, /health → /api/health
  /// ```
  pub fn mount_all_into(&mut self, prefix: &str) -> &mut Self {
    self.scope(prefix, |router| {
      router.mount_all();
    })
  }
}

impl<M: Mode> Router<M> {
  /// Registers the routes that `build` adds under `prefix`; nested scopes join their prefixes.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::router::Router;
  /// use tako::responder::Responder;
  ///
  /// async fn list_users() -> impl Responder { "users" }
  /// async fn create_user() -> impl Responder { "created" }
  ///
  /// let mut router = Router::new();
  /// router.scope("/api/v1", |r| {
  ///     r.get("/users", list_users);
  ///     r.post("/users", create_user);
  /// });
  /// ```
  pub fn scope<F>(&mut self, prefix: &str, build: F) -> &mut Self
  where
    F: FnOnce(&mut Router<M>),
  {
    let saved = self.pending_prefix.take();
    self.pending_prefix = Some(joined(saved.as_deref().unwrap_or_default(), prefix));
    // Restore the prefix even when `build` panics, or later routes would inherit it.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build(self)));
    self.pending_prefix = saved;
    if let Err(payload) = result {
      std::panic::resume_unwind(payload);
    }
    self
  }

  /// Mounts `child`'s routes under `prefix`, keeping its middleware, plugins, state, body limit
  /// and timeout but not its fallback or error handlers; panics on a conflicting route.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::router::Router;
  /// use tako::responder::Responder;
  ///
  /// async fn list_users() -> impl Responder { "users" }
  ///
  /// let mut api = Router::new();
  /// api.get("/users", list_users);
  ///
  /// let mut root = Router::new();
  /// root.nest("/api/v1", api); // /users → /api/v1/users
  /// ```
  #[track_caller]
  pub fn nest(&mut self, prefix: &str, child: Router<M>) -> &mut Self {
    let child = Arc::new(child);

    for (_, weak_vec) in child.routes.iter() {
      for weak in weak_vec {
        let Some(child_route) = weak.upgrade() else {
          continue;
        };

        let path = self.prefixed(&joined(prefix, &child_route.path));
        let mut new_route = child_route.cloned_with_path(path);
        let configured = Arc::get_mut(&mut new_route).expect("new route is uniquely owned");
        configured.scoped_state = Some(Arc::new(crate::router_state::RouterState::layered(
          child_route
            .scoped_state
            .clone()
            .unwrap_or_else(|| child.router_state.clone()),
          self.router_state.clone(),
        )));
        configured.scoped_timeout = configured.scoped_timeout.or(child.timeout);
        if configured.timeout_scope.is_none() && child.answers_timeouts() {
          configured.timeout_scope = Some(child.clone());
        }
        configured.buffering = configured.buffering.within(&child.buffering);

        let existing = new_route.middlewares.load_full();
        let mut merged = Vec::with_capacity(existing.len() + 1);
        merged.push(Step::middleware(M::nest(child.clone())));
        merged.extend(existing.iter().cloned());
        new_route.middlewares.store(Arc::new(merged));
        new_route.middleware_version.bump();
        new_route.has_middleware.store(true, Ordering::Release);

        self.add(new_route);
      }
    }

    #[cfg(all(feature = "signals", not(feature = "plugins")))]
    self.signals.merge_from(&child.signals);
    #[cfg(not(feature = "plugins"))]
    self.observers.merge_from(&child.observers);

    self.nested_routers.push(child);
    self
  }

  /// [`Router::nest`] without a prefix.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::{router::Router, Method, responder::Responder, types::Request};
  ///
  /// async fn api_handler(_req: Request) -> impl Responder {
  ///     "API response"
  /// }
  ///
  /// async fn web_handler(_req: Request) -> impl Responder {
  ///     "Web response"
  /// }
  ///
  /// // Create API router
  /// let mut api_router = Router::new();
  /// api_router.route(Method::GET, "/users", api_handler);
  /// api_router.middleware(async |req, next| {
  ///     println!("API middleware");
  ///     next.run(req).await
  /// });
  ///
  /// // Create main router and merge API router
  /// let mut main_router = Router::new();
  /// main_router.route(Method::GET, "/", web_handler);
  /// main_router.merge(api_router);
  /// ```
  #[track_caller]
  pub fn merge(&mut self, other: Router<M>) -> &mut Self {
    self.nest("", other)
  }
}

/// `prefix` without its trailing slashes, then `path`, each with the leading slash it lacks.
pub(super) fn joined(prefix: &str, path: &str) -> String {
  let prefix = prefix.trim_end_matches('/');
  // `OPTIONS *` names no path, and a catch-all for whole paths takes their slash too.
  if prefix.is_empty() && (path == "*" || path.starts_with("{*")) {
    return path.to_owned();
  }
  let path = if path == "/" && !prefix.is_empty() {
    ""
  } else {
    path
  };
  let mut joined = String::with_capacity(prefix.len() + path.len() + 2);
  for part in [prefix, path] {
    if !part.is_empty() && !part.starts_with('/') {
      joined.push('/');
    }
    joined.push_str(part);
  }
  joined
}

/// Registrations emitted by the route attribute macros; [`Router::mount_all`] replays them.
#[linkme::distributed_slice]
pub static TAKO_ROUTES: [fn(&mut Router)] = [..];
