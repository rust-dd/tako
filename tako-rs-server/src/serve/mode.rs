//! What a worker does differently for a shared or a local router: each mode spawns its own
//! connections, so the compiler checks `Send` only where a shared router needs it.

use std::sync::Arc;

#[cfg(local_router)]
use tako_rs_core::router::Local;
use tako_rs_core::router::Locality;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Shared;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::Peer;
use super::on_tokio::HttpServing;

pub(crate) trait ServeMode: Mode {
  /// Spawns the task serving one HTTP connection of a Tokio listener with locality `Loc`.
  fn spawn_http<Loc: Locality, S, G>(
    serving: &Arc<HttpServing<Self>>,
    connections: &mut JoinSet<()>,
    connection: (S, Peer, G),
    cancel: &CancellationToken,
  ) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: Send + 'static;
}

impl ServeMode for Shared {
  fn spawn_http<Loc: Locality, S, G>(
    serving: &Arc<HttpServing<Self>>,
    connections: &mut JoinSet<()>,
    (stream, peer, lease): (S, Peer, G),
    cancel: &CancellationToken,
  ) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: Send + 'static,
  {
    let connection = serving.serve(stream, peer, lease, cancel);
    super::on_tokio::spawn::<Loc>(connections, connection);
  }
}

#[cfg(local_router)]
impl ServeMode for Local {
  fn spawn_http<Loc: Locality, S, G>(
    serving: &Arc<HttpServing<Self>>,
    connections: &mut JoinSet<()>,
    (stream, peer, lease): (S, Peer, G),
    cancel: &CancellationToken,
  ) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: Send + 'static,
  {
    // Only thread-per-core workers, which run a `LocalSet`, serve a local router.
    connections.spawn_local(serving.serve(stream, peer, lease, cancel));
  }
}
