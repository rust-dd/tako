//! The chainable configuration methods of a registered [`Route`], and the getters dispatch reads.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::Route;
use crate::extractors::json::SimdJsonMode;
use crate::middleware::Hook;
use crate::middleware::Next;
use crate::middleware::Step;
use crate::middleware::Storable;
#[cfg(feature = "plugins")]
use crate::plugins::TakoPlugin;
use crate::responder::Responder;
use crate::router::IntoBoxFuture;
use crate::router::Mode;
#[cfg(feature = "signals")]
use crate::signals::Registration;
#[cfg(feature = "signals")]
use crate::signals::Signal;
#[cfg(feature = "signals")]
use crate::signals::SignalArbiter;
use crate::types::Request;

impl<M: Mode> Route<M> {
  /// Adds middleware that runs after the router's global middleware.
  pub fn middleware<F, Fut, R>(&self, f: F) -> &Self
  where
    F: Fn(Request, Next<M>) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = R> + IntoBoxFuture<M>,
    R: Responder + 'static,
  {
    self.push_middleware(Step::closure(f))
  }

  /// Adds a named [`Middleware`](crate::middleware::Middleware), as [`Route::middleware`] adds
  /// a closure.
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
    self.has_middleware.store(true, Ordering::Release);
    self
  }

  /// Adds a plugin for this route only; its `setup` runs on the route's first request.
  ///
  /// # Examples
  ///
  /// ```rust
  /// # #[cfg(feature = "plugins")]
  /// use tako::{router::Router, Method, responder::Responder, types::Request};
  /// # #[cfg(feature = "plugins")]
  /// use tako::plugins::cors::CorsBuilder;
  ///
  /// # #[cfg(feature = "plugins")]
  /// # async fn handler(_req: Request) -> impl Responder {
  /// #     "Hello, World!"
  /// # }
  ///
  /// # #[cfg(feature = "plugins")]
  /// # fn example() {
  /// let mut router = Router::new();
  /// let route = router.route(Method::GET, "/api/data", handler);
  ///
  /// // Apply CORS only to this route
  /// let cors = CorsBuilder::new()
  ///     .allow_origin("https://example.com")
  ///     .build();
  /// route.plugin(cors);
  /// # }
  /// ```
  #[cfg(feature = "plugins")]
  #[cfg_attr(docsrs, doc(cfg(feature = "plugins")))]
  pub fn plugin<P>(&self, plugin: P) -> &Self
  where
    P: TakoPlugin<M> + Clone + Send + Sync + 'static,
  {
    self.plugins.write().push(Arc::new(plugin));
    self
  }

  /// Runs the plugins' `setup` once against a scratch router, prepends the middleware they
  /// register and takes over their signal handlers.
  #[cfg(feature = "plugins")]
  pub(crate) fn setup_plugins_once(&self) -> Result<(), String> {
    self
      .plugins_initialized
      .get_or_init(|| {
        let scratch = crate::router::Router::<M>::empty();

        let plugins = self.plugins.read();
        for plugin in plugins.iter() {
          let setup = plugin.setup(&scratch).and_then(|()| {
            anyhow::ensure!(
              !scratch.observers.any() && !scratch.router_state.used(),
              "it observes requests or adds state, so it needs `Router::plugin`"
            );
            Ok(())
          });
          setup.map_err(|error| {
            let message = format!("plugin {}: {error:#}", plugin.name());
            tracing::error!(error = %message, "route plugin initialization failed");
            message
          })?;
        }

        #[cfg(feature = "signals")]
        self.signals.merge_from(&scratch.signals);
        let plugin_middlewares = scratch.middlewares.load_full();
        if !plugin_middlewares.is_empty() {
          self.middlewares.rcu(|existing| {
            let mut merged = Vec::with_capacity(plugin_middlewares.len() + existing.len());
            merged.extend(plugin_middlewares.iter().cloned());
            merged.extend(existing.iter().cloned());
            Arc::new(merged)
          });
          self.middleware_version.bump();
          self.has_middleware.store(true, Ordering::Release);
        }
        Ok(())
      })
      .clone()
  }

  /// Answers requests of any other HTTP version with 505; only the first call takes effect.
  pub fn version(&self, version: http::Version) -> &Self {
    if let Err(_existing) = self.http_protocol.set(version) {
      tracing::warn!(
        path = %self.path,
        method = ?self.method,
        existing = ?self.http_protocol.get().copied(),
        requested = ?version,
        "Route::version called twice; subsequent calls are ignored (OnceLock first-wins)",
      );
    }
    self
  }

  /// HTTP/0.9 guard. Shorthand for [`Route::version`] with [`http::Version::HTTP_09`].
  pub fn h09(&self) -> &Self {
    self.version(http::Version::HTTP_09)
  }

  /// HTTP/1.0 guard. Shorthand for [`Route::version`] with [`http::Version::HTTP_10`].
  pub fn h10(&self) -> &Self {
    self.version(http::Version::HTTP_10)
  }

  /// HTTP/1.1 guard. Shorthand for [`Route::version`] with [`http::Version::HTTP_11`].
  pub fn h11(&self) -> &Self {
    self.version(http::Version::HTTP_11)
  }

  /// HTTP/2 guard. Shorthand for [`Route::version`] with [`http::Version::HTTP_2`].
  pub fn h2(&self) -> &Self {
    self.version(http::Version::HTTP_2)
  }

  #[inline]
  pub(crate) fn protocol_guard(&self) -> Option<http::Version> {
    self.http_protocol.get().copied()
  }

  #[cfg(feature = "signals")]
  /// This route's arbiter; its request start and completion signals are emitted on it.
  pub fn signals(&self) -> &SignalArbiter {
    &self.signals
  }

  #[cfg(feature = "signals")]
  /// Returns a clone of this route's signal arbiter for shared usage.
  pub fn signal_arbiter(&self) -> SignalArbiter {
    self.signals.clone()
  }

  #[cfg(feature = "signals")]
  /// Registers a handler for a named signal on this route's arbiter.
  pub fn on_signal<F, Fut>(&self, id: impl Into<String>, handler: F) -> Registration
  where
    F: Fn(Signal) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
  {
    self.signals.on(id, handler)
  }

  #[cfg(feature = "signals")]
  /// Emits a signal through this route's arbiter.
  pub async fn emit_signal(&self, signal: Signal) {
    self.signals.emit(signal).await;
  }

  /// Overrides the router's timeout for this route; only the first call takes effect.
  ///
  /// # Examples
  ///
  /// ```rust,ignore
  /// use std::time::Duration;
  ///
  /// router.route(Method::POST, "/upload", upload_handler)
  ///     .timeout(Duration::from_secs(60));
  /// ```
  pub fn timeout(&self, duration: Duration) -> &Self {
    if let Err(_existing) = self.timeout.set(duration) {
      tracing::warn!(
        path = %self.path,
        method = ?self.method,
        existing_ms = self.timeout.get().copied().unwrap_or_default().as_millis() as u64,
        requested_ms = duration.as_millis() as u64,
        "Route::timeout called twice; subsequent calls are ignored (OnceLock first-wins)",
      );
    }
    self
  }

  #[inline]
  pub(crate) fn get_timeout(&self) -> Option<Duration> {
    self.timeout.get().copied()
  }

  /// When `Json<T>` parses with `sonic-rs` on this route (default: bodies of 2 MiB or more);
  /// needs the `simd-sonic` feature, and only the first call takes effect.
  ///
  /// # Examples
  ///
  /// ```rust,ignore
  /// use tako::extractors::json::SimdJsonMode;
  ///
  /// // Always use SIMD for a heavy ingest endpoint
  /// router.route(Method::POST, "/api/ingest", ingest)
  ///     .simd_json(SimdJsonMode::Always);
  ///
  /// // Use SIMD only above 4 KB
  /// router.route(Method::POST, "/api/batch", batch)
  ///     .simd_json(SimdJsonMode::Threshold(4096));
  ///
  /// // Disable SIMD for a latency-sensitive tiny-payload route
  /// router.route(Method::POST, "/api/ping", ping)
  ///     .simd_json(SimdJsonMode::Never);
  /// ```
  pub fn simd_json(&self, mode: SimdJsonMode) -> &Self {
    if let Err(_existing) = self.simd_json_mode.set(mode) {
      tracing::warn!(
        path = %self.path,
        method = ?self.method,
        existing = ?self.simd_json_mode.get().copied(),
        requested = ?mode,
        "Route::simd_json called twice; subsequent calls are ignored (OnceLock first-wins)",
      );
    }
    self
  }

  #[inline]
  pub(crate) fn get_simd_json_mode(&self) -> Option<SimdJsonMode> {
    self.simd_json_mode.get().copied()
  }
}
