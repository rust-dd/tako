//! Per-router typed state and signal-arbiter accessors.

use std::sync::Arc;

use super::Mode;
use super::Router;
use crate::handler::BoxHandler;
use crate::router_state::MissingRouteState;
use crate::router_state::RouterState;
use crate::router_state::StateType;
#[cfg(feature = "signals")]
use crate::signals::Registration;
#[cfg(feature = "signals")]
use crate::signals::Signal;
#[cfg(feature = "signals")]
use crate::signals::SignalArbiter;

impl<M: Mode> Router<M> {
  /// Stores `value` as this router's `T`, replacing an earlier one, for `State<T>` to read.
  /// Routes of a nested router read its own `T` first, then this one.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::router::Router;
  ///
  /// #[derive(Clone)]
  /// struct Db;
  ///
  /// let mut router = Router::new();
  /// router.with_state(Db);
  /// ```
  pub fn with_state<T: Clone + Send + Sync + 'static>(&mut self, value: T) -> &mut Self {
    self.router_state.insert(value);
    self
  }

  /// The state that [`Router::with_state`] writes to.
  #[inline]
  pub fn router_state(&self) -> &Arc<RouterState> {
    &self.router_state
  }

  /// Checks that every handler finds the state its extractors list. Plugins may add state, so
  /// they are set up first.
  #[doc(hidden)]
  pub fn check_state(&self) -> Result<(), MissingRouteState> {
    let mut missing = Vec::<(StateType, Vec<String>)>::new();
    let mut check = |handler: &BoxHandler<M>, state: &RouterState, name: &dyn Fn() -> String| {
      for wanted in handler.state().filter(|wanted| !state.has(*wanted)) {
        match missing.iter_mut().find(|(seen, _)| *seen == wanted) {
          Some((_, routes)) => routes.push(name()),
          None => missing.push((wanted, vec![name()])),
        }
      }
    };
    for route in self.routes() {
      let state = route.scoped_state.as_ref().unwrap_or(&self.router_state);
      check(&route.handler, state, &|| {
        format!("{} {}", route.method, route.path)
      });
    }
    if let Some(fallback) = &self.fallback {
      check(fallback, &self.router_state, &|| "the fallback".to_owned());
    }
    if missing.is_empty() {
      Ok(())
    } else {
      Err(MissingRouteState { missing })
    }
  }

  #[cfg(feature = "signals")]
  /// This router's arbiter; request start and completion signals are emitted on it.
  pub fn signals(&self) -> &SignalArbiter {
    &self.signals
  }

  #[cfg(feature = "signals")]
  /// Returns a clone of the signal arbiter, useful for sharing through state.
  pub fn signal_arbiter(&self) -> SignalArbiter {
    self.signals.clone()
  }

  #[cfg(feature = "signals")]
  /// Registers a handler for a named signal on this router's arbiter.
  pub fn on_signal<F, Fut>(&self, id: impl Into<String>, handler: F) -> Registration
  where
    F: Fn(Signal) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
  {
    self.signals.on(id, handler)
  }

  #[cfg(feature = "signals")]
  /// Emits a signal through this router's arbiter.
  pub async fn emit_signal(&self, signal: Signal) {
    self.signals.emit(signal).await;
  }
}
