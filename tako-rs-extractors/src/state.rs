//! `State<T>`: the router's `T` from `Router::with_state`, behind a [`StateRef`] that derefs to it.
//!
//! # Examples
//!
//! ```rust
//! use tako::{extractors::state::State, responder::Responder, router::Router, Method};
//!
//! #[derive(Clone)]
//! struct AppConfig { name: String }
//!
//! async fn handler(State(cfg): State<AppConfig>) -> impl Responder { cfg.name.clone() }
//!
//! let mut router = Router::new();
//! router.with_state(AppConfig { name: "demo".into() });
//! router.route(Method::GET, "/", handler);
//! ```

use http::request::Parts;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::FromRequestParts;
use tako_rs_core::extractors::Ready;
use tako_rs_core::responder::Responder;
use tako_rs_core::router_state::StateType;
use tako_rs_core::state::StateRef;
use tako_rs_core::state::lookup;
use tako_rs_core::types::Request;

/// Rejects with 500 when neither the route's router nor one it is nested in holds a `T`.
pub struct State<T>(pub StateRef<T>);

impl<T> Clone for State<T> {
  fn clone(&self) -> Self {
    Self(self.0.clone())
  }
}

/// No `T` for a [`State<T>`]. The type is logged, not sent.
#[derive(Debug)]
pub struct MissingState {
  type_name: &'static str,
}

impl MissingState {
  fn of<T>() -> Self {
    Self {
      type_name: std::any::type_name::<T>(),
    }
  }
}

impl std::fmt::Display for MissingState {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(
      f,
      "the router has no state of type {}; add it with `Router::with_state`",
      self.type_name
    )
  }
}

impl std::error::Error for MissingState {}

impl Responder for MissingState {
  fn into_response(self) -> tako_rs_core::types::Response {
    tracing::error!("{self}");
    tako_rs_core::responder::FrameworkGenerated::mark(
      (
        http::StatusCode::INTERNAL_SERVER_ERROR,
        "missing application state",
      )
        .into_response(),
    )
  }
}

fn found<T: Send + Sync + 'static>(
  extensions: &http::Extensions,
) -> Result<State<T>, MissingState> {
  (lookup::<T>(extensions).map(State)).ok_or_else(MissingState::of::<T>)
}

impl<'a, T> FromRequest<'a> for State<T>
where
  T: Send + Sync + 'static,
{
  type Error = MissingState;
  const ENTRIES: Entries = Entries::STATE;
  const STATE: &'static [StateType] = &[StateType::of::<T>()];
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(found(req.extensions()))
  }
}

impl<'a, T> FromRequestParts<'a> for State<T>
where
  T: Send + Sync + 'static,
{
  type Error = MissingState;
  const ENTRIES: Entries = Entries::STATE;
  const STATE: &'static [StateType] = &[StateType::of::<T>()];
  const READY: Ready = Ready::Always;

  fn from_request_parts(
    parts: &'a mut Parts,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(found(&parts.extensions))
  }
}
