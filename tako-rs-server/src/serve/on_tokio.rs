//! The accept loop every Tokio listener runs, on the shared runtime or on a per-core worker.

use std::future::Future;
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::Peer;
use crate::ServerConfig;
use crate::server::backend::TokioTcpHandler;
#[cfg(unix)]
use crate::server::backend::TokioUnixHandler;

mod http;
pub(crate) use http::HttpServing;

/// A Tokio listener the accept loop can drive.
pub(crate) trait Listener: Send + 'static {
  type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
  /// Held for as long as the connection lives, such as a per-core balancer slot.
  type Guard: Send + 'static;

  /// Label for logs and lifecycle signals: an address or a path.
  fn label(&self) -> String;

  /// Transport name reported with `server.started` and `server.stopped`.
  fn kind(&self) -> &'static str;

  fn accept(
    &mut self,
  ) -> impl Future<Output = io::Result<(Self::Stream, Peer, Self::Guard)>> + Send;

  /// Runs once after the last connection drained.
  fn finish(&self) {}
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
    let _ = stream.set_nodelay(true);
    Ok((stream, Peer::Tcp(addr), ()))
  }
}

/// A bound Unix socket plus the path it removes after shutdown.
#[cfg(unix)]
pub(crate) struct UnixSocket {
  inner: tokio::net::UnixListener,
  path: PathBuf,
  /// Whether this copy removes the socket file after shutdown.
  owner: bool,
}

#[cfg(unix)]
impl UnixSocket {
  /// Takes a bound, non-blocking listener; must run inside a Tokio runtime.
  pub(crate) fn from_std(
    listener: std::os::unix::net::UnixListener,
    path: PathBuf,
    owner: bool,
  ) -> io::Result<Self> {
    Ok(Self {
      inner: tokio::net::UnixListener::from_std(listener)?,
      path,
      owner,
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

  fn finish(&self) {
    if self.owner && !crate::unix_path::is_abstract_path(&self.path) {
      let _ = std::fs::remove_file(&self.path);
    }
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

/// How a listener's connections become tasks.
#[derive(Clone, Copy)]
pub(crate) enum Spawn {
  /// On the multi-thread runtime, where any worker may steal them.
  Shared,
  /// On the current thread's `LocalSet`, as a per-core worker does.
  Local,
}

impl Spawn {
  pub(crate) fn run<F>(self, connections: &mut JoinSet<()>, connection: F)
  where
    F: Future<Output = ()> + Send + 'static,
  {
    match self {
      Self::Shared => connections.spawn(connection),
      Self::Local => connections.spawn_local(connection),
    };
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
  fn start<G: Send + 'static>(
    &self,
    connections: &mut JoinSet<()>,
    spawn: Spawn,
    connection: (S, Peer, G),
    cancel: &CancellationToken,
  );

  /// Asks every open connection to close gracefully.
  fn stop(&self) {}

  /// Waits for what outlives its connection, such as an upgraded session.
  fn drained(&self) -> impl Future<Output = ()> + Send {
    async {}
  }

  /// Cancels what [`Self::drained`] waits for.
  fn abort(&self) {}
}

/// A `Tcp` listener's handler, wrapped because the bare `dyn` type's lifetimes fail the accept
/// loop's `Send` proof.
pub(crate) struct RawTcp(pub(crate) TokioTcpHandler);

/// A `RawUnix` listener's handler.
#[cfg(unix)]
pub(crate) struct RawUnix(pub(crate) TokioUnixHandler);

impl Serving<TcpStream> for RawTcp {
  fn name(&self) -> &'static str {
    "raw TCP"
  }

  fn start<G: Send + 'static>(
    &self,
    connections: &mut JoinSet<()>,
    spawn: Spawn,
    (stream, peer, lease): (TcpStream, Peer, G),
    _: &CancellationToken,
  ) {
    let handler = Arc::clone(&self.0);
    spawn.run(connections, async move {
      let _lease = lease;
      let Peer::Tcp(addr) = peer else { return };
      if let Err(err) = handler(stream, addr).await {
        tracing::error!("TCP connection error from {addr}: {err}");
      }
    });
  }
}

#[cfg(unix)]
impl Serving<tokio::net::UnixStream> for RawUnix {
  fn name(&self) -> &'static str {
    "raw Unix"
  }

  fn start<G: Send + 'static>(
    &self,
    connections: &mut JoinSet<()>,
    spawn: Spawn,
    (stream, peer, lease): (tokio::net::UnixStream, Peer, G),
    _: &CancellationToken,
  ) {
    let handler = Arc::clone(&self.0);
    spawn.run(connections, async move {
      let _lease = lease;
      let Peer::Unix(peer) = peer else { return };
      if let Err(err) = handler(stream, peer).await {
        tracing::error!("Unix socket connection error: {err}");
      }
    });
  }
}

/// Serves `listener` until `stop` resolves, then drains for at most `config.drain_timeout`.
pub(crate) async fn accept_loop<L, H>(
  mut listener: L,
  serving: H,
  config: &ServerConfig,
  stop: impl Future<Output = ()>,
  spawn: Spawn,
) -> Result<(), BoxError>
where
  L: Listener,
  H: Serving<L::Stream>,
{
  let label = listener.label();
  #[cfg(feature = "signals")]
  signal_tx::emit_server_started(&label, listener.kind(), serving.is_tls()).await;
  tracing::debug!(
    "Tako {} listening on {} {label}",
    serving.name(),
    listener.kind()
  );

  let semaphore = config
    .max_connections
    .map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
  let mut backoff = config.accept_backoff;
  let cancel = CancellationToken::new();
  let mut connections = JoinSet::new();
  let mut stop = std::pin::pin!(stop);

  loop {
    let (stream, peer, guard) = tokio::select! {
      result = listener.accept() => match result {
        Ok(accepted) => {
          backoff.reset();
          accepted
        }
        Err(err) => {
          tracing::warn!("accept on {label} failed: {err}; backing off");
          tokio::select! {
            () = &mut stop => break,
            () = backoff.sleep_and_grow() => continue,
          }
        }
      },
      () = &mut stop => break,
    };

    let permit = match &semaphore {
      Some(semaphore) => tokio::select! {
        biased;
        () = &mut stop => break,
        permit = semaphore.clone().acquire_owned() => match permit {
          Ok(permit) => Some(permit),
          Err(_) => continue,
        },
      },
      None => None,
    };

    let connection = (stream, peer, (guard, permit));
    serving.start(&mut connections, spawn, connection, &cancel);
    while connections.try_join_next().is_some() {}
  }

  tracing::debug!("{label}: shutting down, draining connections");
  cancel.cancel();
  serving.stop();
  let drain = tokio::time::timeout(config.drain_timeout, async {
    while connections.join_next().await.is_some() {}
    serving.drained().await;
  });
  if drain.await.is_err() {
    tracing::warn!(
      "{label}: drain timeout ({:?}) exceeded, aborting {} connections",
      config.drain_timeout,
      connections.len()
    );
    serving.abort();
    connections.shutdown().await;
    serving.drained().await;
  }

  listener.finish();
  #[cfg(feature = "signals")]
  signal_tx::emit_server_stopped(&label, listener.kind(), serving.is_tls()).await;
  Ok(())
}
