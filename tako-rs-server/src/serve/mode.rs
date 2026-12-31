//! What a worker does differently for a shared or a local router: each mode spawns its own
//! connections, so the compiler checks `Send` only where a shared router needs it.

use std::sync::Arc;

#[cfg(local_router)]
use tako_rs_core::router::Local;
use tako_rs_core::router::Locality;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Shared;
use tokio::task::JoinSet;

use super::Connection;
use super::HttpServing;
use super::Peer;
use super::connection::serve;

pub(crate) trait ServeMode: Mode {
  /// Spawns the task serving one HTTP connection of a Tokio listener with locality `Loc`.
  fn spawn_http<Loc: Locality, S: Connection>(
    serving: &Arc<HttpServing<Self>>,
    connections: &mut JoinSet<()>,
    io: S,
    peer: Peer,
  );
}

impl ServeMode for Shared {
  fn spawn_http<Loc: Locality, S: Connection>(
    serving: &Arc<HttpServing<Self>>,
    connections: &mut JoinSet<()>,
    io: S,
    peer: Peer,
  ) {
    super::on_tokio::spawn::<Loc>(connections, serve(Arc::clone(serving), io, peer));
  }
}

#[cfg(local_router)]
impl ServeMode for Local {
  fn spawn_http<Loc: Locality, S: Connection>(
    serving: &Arc<HttpServing<Self>>,
    connections: &mut JoinSet<()>,
    io: S,
    peer: Peer,
  ) {
    // Only thread-per-core workers, which run a `LocalSet`, serve a local router.
    connections.spawn_local(serve(Arc::clone(serving), io, peer));
  }
}
