//! The [`Route`] struct and its construction.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use arc_swap::ArcSwap;
use http::Method;
#[cfg(any(feature = "plugins", feature = "utoipa", feature = "vespera"))]
use parking_lot::RwLock;
use thread_local::ThreadLocal;

use crate::extractors::json::SimdJsonMode;
use crate::handler::BoxHandler;
use crate::middleware::Step;
#[cfg(any(feature = "utoipa", feature = "vespera"))]
use crate::openapi::RouteOpenApi;
#[cfg(feature = "plugins")]
use crate::plugins::TakoPlugin;
use crate::router::Mode;
use crate::router::Shared;
use crate::router::chain::PerThread;
use crate::router::chain::Version;
#[cfg(feature = "signals")]
use crate::signals::SignalArbiter;

/// A registered route; chain its methods off the `Arc<Route>` that registration returns.
#[doc(alias = "route")]
pub struct Route<M: Mode = Shared> {
  /// The full registered path, including any scope or nest prefix.
  pub path: Arc<str>,
  /// Per-thread copies of `path` and its parameter names, handed out as `MatchedPath` and path
  /// parameter keys, so concurrent requests do not all count references to one allocation.
  names: ThreadLocal<Names>,
  pub method: Method,
  pub(crate) handler: BoxHandler<M>,
  /// Every change must also set `has_middleware`, which dispatch checks to skip the chain.
  pub(crate) middlewares: ArcSwap<Vec<Step<M>>>,
  pub(crate) has_middleware: AtomicBool,
  pub(crate) middleware_version: Version,
  /// Per-thread copies of the middleware chain, ending in the handler, and of `scoped_state`.
  pub(crate) per_thread: PerThread<M, (usize, usize)>,
  /// Whether trailing slash redirection is enabled.
  pub tsr: bool,
  #[cfg(feature = "plugins")]
  pub(crate) plugins: RwLock<Vec<Arc<dyn TakoPlugin<M>>>>,
  /// Publishes plugin middleware before concurrent requests can proceed.
  #[cfg(feature = "plugins")]
  pub(crate) plugins_initialized: OnceLock<Result<(), String>>,
  /// Version guard, set once by [`Route::version`] or its `h*` shorthands.
  pub(crate) http_protocol: OnceLock<http::Version>,
  #[cfg(feature = "signals")]
  pub(crate) signals: SignalArbiter,
  #[cfg(any(feature = "utoipa", feature = "vespera"))]
  pub(crate) openapi: RwLock<Option<RouteOpenApi>>,
  /// Route-specific timeout override (set once at registration, lock-free reads).
  pub(crate) timeout: OnceLock<Duration>,
  /// Route-level SIMD JSON dispatch mode (set once at registration, lock-free reads).
  pub(crate) simd_json_mode: OnceLock<SimdJsonMode>,
  pub(crate) scoped_state: Option<Arc<crate::router_state::RouterState>>,
  /// The timeout of the innermost nested router that has one.
  pub(crate) scoped_timeout: Option<Duration>,
  /// The innermost nested router that says how a late request is answered.
  pub(crate) timeout_scope: Option<Arc<crate::router::Router<M>>>,
  pub(crate) buffering: crate::router::Buffering,
}

impl<M: Mode> Route<M> {
  pub(crate) fn new(
    path: String,
    method: Method,
    handler: BoxHandler<M>,
    tsr: Option<bool>,
  ) -> Self {
    Self {
      path: path.into(),
      names: ThreadLocal::new(),
      method,
      handler,
      middlewares: ArcSwap::new(Arc::default()),
      has_middleware: AtomicBool::new(false),
      middleware_version: Version::default(),
      per_thread: PerThread::new(),
      tsr: tsr.unwrap_or(false),
      #[cfg(feature = "plugins")]
      plugins: RwLock::new(Vec::new()),
      #[cfg(feature = "plugins")]
      plugins_initialized: OnceLock::new(),
      http_protocol: OnceLock::new(),
      #[cfg(feature = "signals")]
      signals: SignalArbiter::new(),
      #[cfg(any(feature = "utoipa", feature = "vespera"))]
      openapi: RwLock::new(None),
      timeout: OnceLock::new(),
      simd_json_mode: OnceLock::new(),
      scoped_state: None,
      scoped_timeout: None,
      timeout_scope: None,
      buffering: crate::router::Buffering::default(),
    }
  }

  fn names(&self) -> &Names {
    self.names.get_or(|| Names {
      path: Arc::from(&*self.path),
      keys: parameter_keys(&self.path),
    })
  }

  /// Returns this thread's copy of the route path for `MatchedPath`.
  pub(crate) fn matched_path(&self) -> Arc<str> {
    Arc::clone(&self.names().path)
  }

  /// This thread's copy of the parameter name `key`, or a new one for a name the path lacks.
  pub(crate) fn parameter_key(&self, key: &str) -> Arc<str> {
    (self.names().keys.iter())
      .find(|candidate| candidate.as_ref() == key)
      .cloned()
      .unwrap_or_else(|| Arc::from(key))
  }

  /// Copies the route under `new_path`; plugins are shared and their middleware is not added twice.
  pub(crate) fn cloned_with_path(&self, new_path: String) -> Arc<Self> {
    let cloned = Self {
      path: new_path.into(),
      names: ThreadLocal::new(),
      scoped_state: self.scoped_state.clone(),
      scoped_timeout: self.scoped_timeout,
      timeout_scope: self.timeout_scope.clone(),
      buffering: self.buffering.clone(),
      method: self.method.clone(),
      handler: self.handler.clone(),
      middlewares: ArcSwap::new(self.middlewares.load_full()),
      has_middleware: AtomicBool::new(self.has_middleware.load(Ordering::Acquire)),
      middleware_version: Version::default(),
      per_thread: PerThread::new(),
      tsr: self.tsr,
      #[cfg(feature = "plugins")]
      plugins: RwLock::new(self.plugins.read().clone()),
      #[cfg(feature = "plugins")]
      plugins_initialized: self.plugins_initialized.clone(),
      http_protocol: {
        let lock = OnceLock::new();
        if let Some(v) = self.http_protocol.get() {
          let _ = lock.set(*v);
        }
        lock
      },
      // Shared, so handlers registered on the original route still fire.
      #[cfg(feature = "signals")]
      signals: self.signals.clone(),
      #[cfg(any(feature = "utoipa", feature = "vespera"))]
      openapi: RwLock::new(self.openapi.read().clone()),
      timeout: {
        let lock = OnceLock::new();
        if let Some(v) = self.timeout.get() {
          let _ = lock.set(*v);
        }
        lock
      },
      simd_json_mode: {
        let lock = OnceLock::new();
        if let Some(v) = self.simd_json_mode.get() {
          let _ = lock.set(*v);
        }
        lock
      },
    };
    Arc::new(cloned)
  }
}

struct Names {
  path: Arc<str>,
  keys: Box<[Arc<str>]>,
}

fn parameter_keys(path: &str) -> Box<[Arc<str>]> {
  path
    .split('{')
    .skip(1)
    .filter_map(|segment| {
      segment
        .split_once('}')
        .map(|(key, _)| Arc::from(key.trim_start_matches('*')))
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use http::Method;

  use super::Route;
  use crate::handler::BoxHandler;
  use crate::types::Request;

  fn route(path: &str) -> Route {
    let handler = BoxHandler::new::<_, (Request,)>(|_req: Request| async { "ok" });
    Route::new(path.to_string(), Method::GET, handler, None)
  }

  #[test]
  fn matched_path_reuses_one_copy_per_thread() {
    let route = route("/users/{id}");
    let first = route.matched_path();
    let second = route.matched_path();
    assert_eq!(&*first, "/users/{id}");
    assert!(Arc::ptr_eq(&first, &second));
    assert!(!Arc::ptr_eq(&first, &route.path));
  }

  #[test]
  fn matched_path_gives_each_thread_its_own_copy() {
    let route = route("/users/{id}");
    let here = route.matched_path();
    let there = std::thread::scope(|scope| scope.spawn(|| route.matched_path()).join().unwrap());
    assert_eq!(&*there, "/users/{id}");
    assert!(!Arc::ptr_eq(&here, &there));
  }
}
