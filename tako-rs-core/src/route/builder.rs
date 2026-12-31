//! The chainable configuration methods of a registered [`Route`], and the getters dispatch reads.

use std::ops::BitOr;
#[cfg(feature = "plugins")]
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
use crate::router::Mode;
use crate::router::ModeCall;
#[cfg(feature = "signals")]
use crate::signals::Registration;
#[cfg(feature = "signals")]
use crate::signals::Signal;
#[cfg(feature = "signals")]
use crate::signals::SignalArbiter;
use crate::types::Request;

impl<M: Mode> Route<M> {
  /// Adds middleware that runs after the router's global middleware.
  pub fn middleware<F, R>(&self, f: F) -> &Self
  where
    F: AsyncFn(Request, Next<M>) -> R + ModeCall<M, (Request, Next<M>)> + Send + Sync + 'static,
    R: Responder,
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

  fn push_middleware(&self, step: Step<M>) -> &Self {
    self.middleware.push(&step);
    self
  }

  /// Adds a plugin for this route only; its `setup` runs when the server starts.
  ///
  /// # Examples
  ///
  /// ```rust
  /// # #[cfg(feature = "plugins")]
  /// use tako::{router::Router, Method, responder::Responder, types::Request};
  /// # #[cfg(feature = "plugins")]
  /// use tako::plugins::rate_limiter::RateLimiterBuilder;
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
  /// // Limit only this route
  /// route.plugin(RateLimiterBuilder::new().max_requests(10).build());
  /// # }
  /// ```
  #[cfg(feature = "plugins")]
  #[cfg_attr(docsrs, doc(cfg(feature = "plugins")))]
  pub fn plugin<P>(&self, plugin: P) -> &Self
  where
    P: TakoPlugin<M>,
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
        self.middleware.prepend(&scratch.middleware.load());
        Ok(())
      })
      .clone()
  }

  /// Limits the route to `version`: a request of another HTTP version gets a 505. Further calls
  /// add versions, so `.h11().h2()` allows both.
  pub fn version(&self, version: http::Version) -> &Self {
    self.versions([version])
  }

  /// [`Route::version`] for each of `versions`; an empty list sets no limit.
  pub fn versions(&self, versions: impl IntoIterator<Item = http::Version>) -> &Self {
    let added = versions.into_iter().map(version_bit).fold(0, BitOr::bitor);
    self.versions.fetch_or(added, Ordering::Relaxed);
    self
  }

  /// Shorthand for [`Route::version`] with [`http::Version::HTTP_10`].
  pub fn h10(&self) -> &Self {
    self.version(http::Version::HTTP_10)
  }

  /// Shorthand for [`Route::version`] with [`http::Version::HTTP_11`].
  pub fn h11(&self) -> &Self {
    self.version(http::Version::HTTP_11)
  }

  /// Shorthand for [`Route::version`] with [`http::Version::HTTP_2`].
  pub fn h2(&self) -> &Self {
    self.version(http::Version::HTTP_2)
  }

  /// Shorthand for [`Route::version`] with [`http::Version::HTTP_3`].
  pub fn h3(&self) -> &Self {
    self.version(http::Version::HTTP_3)
  }

  #[inline]
  pub(crate) fn limits_versions(&self) -> bool {
    self.versions.load(Ordering::Relaxed) != 0
  }

  #[inline]
  pub(crate) fn allows(&self, version: http::Version) -> bool {
    let allowed = self.versions.load(Ordering::Relaxed);
    allowed == 0 || allowed & version_bit(version) != 0
  }

  /// This route's arbiter; its request start and completion signals are emitted on it.
  #[cfg(feature = "signals")]
  pub fn signals(&self) -> &SignalArbiter {
    &self.signals
  }

  /// Returns a clone of this route's signal arbiter for shared usage.
  #[cfg(feature = "signals")]
  pub fn signal_arbiter(&self) -> SignalArbiter {
    self.signals.clone()
  }

  /// Registers a handler for a named signal on this route's arbiter.
  #[cfg(feature = "signals")]
  pub fn on_signal<F, Fut>(&self, id: impl Into<String>, handler: F) -> Registration
  where
    F: Fn(Signal) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
  {
    self.signals.on(id, handler)
  }

  /// Emits a signal through this route's arbiter.
  #[cfg(feature = "signals")]
  pub async fn emit_signal(&self, signal: Signal) {
    self.signals.emit(signal).await;
  }

  /// Overrides the router's timeout for this route; only the first call takes effect.
  pub fn timeout(&self, duration: Duration) -> &Self {
    if let Err(_existing) = self.timeout.set(duration) {
      tracing::warn!(
        path = %self.path,
        method = ?self.method,
        existing_ms = self.timeout.get().copied().unwrap_or_default().as_millis() as u64,
        requested_ms = duration.as_millis() as u64,
        "Route::timeout was called before; this call is ignored",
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
  pub fn simd_json(&self, mode: SimdJsonMode) -> &Self {
    if let Err(_existing) = self.simd_json_mode.set(mode) {
      tracing::warn!(
        path = %self.path,
        method = ?self.method,
        existing = ?self.simd_json_mode.get().copied(),
        requested = ?mode,
        "Route::simd_json was called before; this call is ignored",
      );
    }
    self
  }

  #[inline]
  pub(crate) fn get_simd_json_mode(&self) -> Option<SimdJsonMode> {
    self.simd_json_mode.get().copied()
  }
}

/// The bit of `version` in a route's set of versions.
fn version_bit(version: http::Version) -> u8 {
  match version {
    http::Version::HTTP_09 => 1,
    http::Version::HTTP_10 => 1 << 1,
    http::Version::HTTP_11 => 1 << 2,
    http::Version::HTTP_2 => 1 << 3,
    http::Version::HTTP_3 => 1 << 4,
    other => unreachable!("the `http` crate has no {other:?}"),
  }
}
