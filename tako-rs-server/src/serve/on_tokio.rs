//! The accept loop every Tokio listener runs, on the shared runtime or on a per-core worker.

use std::future::Future;
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use tako_rs_core::router::Locality;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::Stage;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::task::JoinSet;

use super::Connection;
use super::HttpServing;
use super::Peer;
use super::mode::ServeMode;
use super::stop::Stop;
use crate::ServerConfig;
use crate::backoff::Backoff;
use crate::server::backend::Tokio;
use crate::server::handler::TcpHandler;
#[cfg(unix)]
use crate::server::handler::UnixHandler;
use crate::server::supervisor::Drain;
#[cfg(unix)]
use crate::unix_path::SocketFile;

mod socket;

/// A Tokio listener the accept loop can drive.
pub(crate) trait Listener: Send + 'static {
  type Stream: Connection;
  /// Held for as long as the connection lives, such as a per-core balancer slot.
  type Guard: Send + 'static;

  /// Label for logs and lifecycle signals: an address or a path.
  fn label(&self) -> String;

  /// Transport name reported with `server.started` and `server.stopped`.
  fn kind(&self) -> &'static str;

  fn accept(
    &mut self,
  ) -> impl Future<Output = io::Result<(Self::Stream, Peer, Self::Guard)>> + Send;
}

impl Listener for TcpListener {
  type Stream = TcpStream;
  type Guard = ();

  fn label(&self) -> String {
    self
      .local_addr()
      .map_or_else(|_| "tcp".to_owned(), |addr| addr.to_string())
  }

  fn kind(&self) -> &'static str {
    "tcp"
  }

  async fn accept(&mut self) -> io::Result<(TcpStream, Peer, ())> {
    let (stream, addr) = TcpListener::accept(self).await?;
    #[cfg(not(unix))]
    let _ = stream.set_nodelay(true);
    Ok((stream, Peer::tcp(addr), ()))
  }
}

/// A bound Unix socket and its path.
#[cfg(unix)]
pub(crate) struct UnixSocket {
  _file: Option<SocketFile>,
  inner: tokio::net::UnixListener,
  path: PathBuf,
}

#[cfg(unix)]
impl UnixSocket {
  /// Takes a bound, non-blocking listener; must run inside a Tokio runtime.
  pub(crate) fn from_std(
    file: Option<SocketFile>,
    listener: std::os::unix::net::UnixListener,
    path: PathBuf,
  ) -> io::Result<Self> {
    Ok(Self {
      _file: file,
      inner: tokio::net::UnixListener::from_std(listener)?,
      path,
    })
  }
}

#[cfg(unix)]
impl Listener for UnixSocket {
  type Stream = tokio::net::UnixStream;
  type Guard = ();

  fn label(&self) -> String {
    self.path.display().to_string()
  }

  fn kind(&self) -> &'static str {
    "unix"
  }

  async fn accept(&mut self) -> io::Result<(Self::Stream, Peer, ())> {
    let (stream, addr) = self.inner.accept().await?;
    let peer = tako_rs_core::conn_info::UnixPeerAddr {
      path: addr.as_pathname().map(std::path::Path::to_path_buf),
    };
    Ok((stream, Peer::Unix(peer), ()))
  }
}

#[cfg(all(target_os = "linux", feature = "vsock"))]
impl Listener for tokio_vsock::VsockListener {
  type Stream = tokio_vsock::VsockStream;
  type Guard = ();

  fn label(&self) -> String {
    self.local_addr().map_or_else(
      |_| "vsock".to_owned(),
      |addr| format!("{}:{}", addr.cid(), addr.port()),
    )
  }

  fn kind(&self) -> &'static str {
    "vsock"
  }

  async fn accept(&mut self) -> io::Result<(Self::Stream, Peer, ())> {
    let (stream, addr) = tokio_vsock::VsockListener::accept(self).await?;
    let peer = Peer::Other(format!("vsock:{}:{}", addr.cid(), addr.port()));
    Ok((stream, peer, ()))
  }
}

/// Spawns a listener's connection: a shared one where any worker may steal it, a local one on the
/// current thread's `LocalSet`, as a per-core worker does.
pub(crate) fn spawn<Loc: Locality>(
  connections: &mut JoinSet<()>,
  connection: impl Future<Output = ()> + Send + 'static,
) {
  if Loc::LOCAL {
    connections.spawn_local(connection);
  } else {
    connections.spawn(connection);
  }
}

/// What the accept loop does with each connection: serve HTTP on it or call a raw handler.
pub(crate) trait Serving<S>: Send + Sync + 'static {
  /// What the listener speaks, for its startup log.
  fn name(&self) -> &'static str;

  /// Whether lifecycle signals report the listener as TLS.
  #[cfg(feature = "signals")]
  fn is_tls(&self) -> bool {
    false
  }

  /// Spawns the task serving one connection, which holds `lease` until it ends.
  fn start<Loc: Locality, G: Send + 'static>(
    &self,
    connections: &mut JoinSet<()>,
    connection: (S, Peer, G),
  );

  /// Asks every open connection to close gracefully, as far as the shutdown has come.
  fn stop(&self, _: Stage) {}

  /// Waits for what outlives its connection, such as an upgraded session.
  fn drained(&self) -> impl Future<Output = ()> + Send {
    async {}
  }

  /// Cancels what [`Self::drained`] waits for.
  fn abort(&self) {}
}

impl<S: Connection, M: ServeMode> Serving<S> for Arc<HttpServing<M>> {
  fn name(&self) -> &'static str {
    self.protocol.name()
  }

  #[cfg(feature = "signals")]
  fn is_tls(&self) -> bool {
    self.protocol.is_tls()
  }

  fn start<Loc: Locality, G: Send + 'static>(
    &self,
    connections: &mut JoinSet<()>,
    (stream, peer, lease): (S, Peer, G),
  ) {
    M::spawn_http::<Loc, _>(self, connections, Leased::new(stream, lease), peer);
  }

  fn stop(&self, stage: Stage) {
    self.enter(stage);
  }

  fn drained(&self) -> impl Future<Output = ()> + Send {
    self.upgrades.join()
  }

  fn abort(&self) {
    self.upgrades.abort();
  }
}

/// A `Tcp` listener's handler; its tasks are local exactly when the worker's are.
pub(crate) struct RawTcp(pub(crate) TcpHandler<Tokio>);

/// A `RawUnix` listener's handler.
#[cfg(unix)]
pub(crate) struct RawUnix(pub(crate) UnixHandler<Tokio>);

impl Serving<TcpStream> for RawTcp {
  fn name(&self) -> &'static str {
    "raw TCP"
  }

  fn start<Loc: Locality, G: Send + 'static>(
    &self,
    connections: &mut JoinSet<()>,
    (stream, peer, lease): (TcpStream, Peer, G),
  ) {
    let Peer::Tcp(addr) = peer else { return };
    self.0.spawn(connections, (stream, addr), move |served| {
      drop(lease);
      if let Err(err) = served {
        super::report(addr, &err);
      }
    });
  }
}

#[cfg(unix)]
impl Serving<tokio::net::UnixStream> for RawUnix {
  fn name(&self) -> &'static str {
    "raw Unix"
  }

  fn start<Loc: Locality, G: Send + 'static>(
    &self,
    connections: &mut JoinSet<()>,
    (stream, peer, lease): (tokio::net::UnixStream, Peer, G),
  ) {
    let Peer::Unix(peer) = peer else { return };
    self.0.spawn(connections, (stream, peer), move |served| {
      drop(lease);
      if let Err(err) = served {
        super::report("a Unix socket", &err);
      }
    });
  }
}

/// Serves `listener` until `stop` resolves with the end of the shutdown, then drains for at most
/// `config.drain_timeout`; its connections have locality `Loc`.
pub(crate) async fn accept_loop<Loc, L, H>(
  mut listener: L,
  serving: H,
  config: &ServerConfig,
  stop: impl Future<Output = Instant>,
) -> Result<Drain, BoxError>
where
  Loc: Locality,
  L: Listener,
  H: Serving<L::Stream>,
{
  let label = listener.label();
  let kind = listener.kind();
  #[cfg(feature = "signals")]
  signal_tx::emit_server_started(&label, kind, serving.is_tls()).await;
  tracing::debug!("Tako {} listening on {kind} {label}", serving.name());

  let semaphore = config
    .max_connections
    .map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
  let mut backoff = Backoff::new();
  let mut connections = JoinSet::new();
  let stop = std::pin::pin!(stop);
  let mut stop = Stop::new(stop);

  while let Some(accepted) = stop.or(listener.accept()).await {
    let (stream, peer, guard) = match accepted {
      Ok(accepted) => {
        backoff.reset();
        accepted
      }
      Err(err) => {
        tracing::warn!("accept on {label} failed: {err}; backing off");
        match stop.or(backoff.sleep()).await {
          Some(()) => continue,
          None => break,
        }
      }
    };

    let permit = match &semaphore {
      Some(semaphore) => match stop.or(semaphore.clone().acquire_owned()).await {
        Some(Ok(permit)) => Some(permit),
        Some(Err(_)) => continue,
        None => break,
      },
      None => None,
    };

    let connection = (stream, peer, (guard, permit));
    serving.start::<Loc, _>(&mut connections, connection);
    while connections.try_join_next().is_some() {}
  }

  tracing::debug!("{label}: shutting down, draining connections");
  drop(listener);
  let drained = tokio::time::timeout(config.drain_timeout, async {
    let ended = async { while connections.join_next().await.is_some() {} };
    stop.drain(ended, |stage| serving.stop(stage)).await;
    serving.drained().await;
  });
  let mut drain = Drain::Done;
  if drained.await.is_err() {
    drain = Drain::Cut;
    tracing::warn!(
      "{label}: drain timeout ({:?}) exceeded, dropping {} connections",
      config.drain_timeout,
      connections.len()
    );
    serving.abort();
    connections.shutdown().await;
    serving.drained().await;
  }

  #[cfg(feature = "signals")]
  signal_tx::emit_server_stopped(&label, kind, serving.is_tls()).await;
  Ok(drain)
}
