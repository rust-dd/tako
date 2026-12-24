//! What a worker does differently for a shared or a local router: each mode spawns its own
//! connections, so the compiler checks `Send` only where a shared router needs it.

use std::sync::Arc;

#[cfg(feature = "local-router")]
use tako_rs_core::router::Local;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::router::Shared;
#[cfg(not(feature = "compio"))]
use tokio::io::AsyncRead;
#[cfg(not(feature = "compio"))]
use tokio::io::AsyncWrite;
#[cfg(not(feature = "compio"))]
use tokio::task::JoinSet;
#[cfg(not(feature = "compio"))]
use tokio_util::sync::CancellationToken;

#[cfg(not(feature = "compio"))]
use super::Peer;
#[cfg(not(feature = "compio"))]
use super::on_tokio::HttpServing;
#[cfg(not(feature = "compio"))]
use super::on_tokio::Spawn;

pub(crate) trait ServeMode: Mode {
  /// Whether the router's futures may move between threads, as HTTP/3 listeners need.
  #[cfg_attr(not(feature = "http3"), allow(dead_code))]
  const SHARED: bool;

  /// This router as a shared one, if it is.
  #[cfg_attr(not(feature = "http3"), allow(dead_code))]
  fn shared(router: &Arc<Router<Self>>) -> Option<Arc<Router<Shared>>>;

  /// Marks the calling thread as a worker of this router.
  fn enter_worker() {}

  /// Spawns the task serving one HTTP connection of a Tokio listener.
  #[cfg(not(feature = "compio"))]
  fn spawn_http<S, G>(
    serving: &Arc<HttpServing<Self>>,
    connections: &mut JoinSet<()>,
    spawn: Spawn,
    connection: (S, Peer, G),
    cancel: &CancellationToken,
  ) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: Send + 'static;
}

impl ServeMode for Shared {
  const SHARED: bool = true;

  fn shared(router: &Arc<Router<Self>>) -> Option<Arc<Router<Shared>>> {
    Some(Arc::clone(router))
  }

  #[cfg(not(feature = "compio"))]
  fn spawn_http<S, G>(
    serving: &Arc<HttpServing<Self>>,
    connections: &mut JoinSet<()>,
    spawn: Spawn,
    (stream, peer, lease): (S, Peer, G),
    cancel: &CancellationToken,
  ) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: Send + 'static,
  {
    let connection = serving.serve(stream, peer, lease, cancel);
    spawn.run(connections, connection);
  }
}

#[cfg(feature = "local-router")]
impl ServeMode for Local {
  const SHARED: bool = false;

  fn shared(_: &Arc<Router<Self>>) -> Option<Arc<Router<Shared>>> {
    None
  }

  fn enter_worker() {
    tako_rs_core::rt::enter_local_worker();
  }

  #[cfg(not(feature = "compio"))]
  fn spawn_http<S, G>(
    serving: &Arc<HttpServing<Self>>,
    connections: &mut JoinSet<()>,
    _: Spawn,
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
