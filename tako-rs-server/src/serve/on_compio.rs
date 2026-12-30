//! The accept loop every compio listener runs, one per listener on each worker thread.

use std::future::Future;
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;

use compio::io::AsyncRead;
use compio::io::AsyncWrite;
use compio::io::util::Splittable;
use compio_driver::ToSharedFd;
use futures_util::FutureExt;
use futures_util::StreamExt;
use futures_util::future::Either;
use futures_util::stream::FuturesUnordered;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;

use super::Peer;
use crate::ServerConfig;
use crate::server::backend::Compio;
use crate::server::handler::TcpHandler;
#[cfg(unix)]
use crate::server::handler::UnixHandler;
use crate::server::supervisor::Drain;

mod http;
mod socket;
pub(crate) use http::HttpServing;

/// A compio socket that HTTP can be served on.
pub(crate) trait Stream:
  AsyncRead
  + AsyncWrite
  + Splittable<
    ReadHalf: AsyncRead + Unpin + 'static,
    WriteHalf: AsyncWrite + ToSharedFd<socket2::Socket> + Unpin + 'static,
  > + 'static
{
}

impl Stream for compio::net::TcpStream {}
#[cfg(unix)]
impl Stream for compio::net::UnixStream {}

/// A compio listener the accept loop can drive.
pub(crate) trait Listener {
  type Stream: Stream;
  /// Held for as long as the connection lives, such as a per-core balancer slot.
  type Guard: Send + 'static;

  /// Label for logs and lifecycle signals: an address or a path.
  fn label(&self) -> String;

  /// Transport name reported with `server.started` and `server.stopped`.
  fn kind(&self) -> &'static str;

  fn accept(&mut self) -> impl Future<Output = io::Result<(Self::Stream, Peer, Self::Guard)>>;

  /// Runs once after the last connection drained.
  fn finish(&self) {}
}

impl Listener for compio::net::TcpListener {
  type Stream = compio::net::TcpStream;
  type Guard = ();

  fn label(&self) -> String {
    self
      .local_addr()
      .map_or_else(|_| "tcp".to_owned(), |addr| addr.to_string())
  }

  fn kind(&self) -> &'static str {
    "tcp"
  }

  async fn accept(&mut self) -> io::Result<(Self::Stream, Peer, ())> {
    let (stream, addr) = compio::net::TcpListener::accept(self).await?;
    #[cfg(not(unix))]
    let _ = stream.set_nodelay(true);
    Ok((stream, Peer::tcp(addr), ()))
  }
}

/// A bound Unix socket plus the path it removes after shutdown.
#[cfg(unix)]
pub(crate) struct UnixSocket {
  inner: compio::net::UnixListener,
  path: PathBuf,
  /// Whether this copy removes the socket file after shutdown.
  owner: bool,
}

#[cfg(unix)]
impl UnixSocket {
  /// Takes a bound listener; must run inside the compio runtime that drives it.
  pub(crate) fn from_std(
    listener: std::os::unix::net::UnixListener,
    path: PathBuf,
    owner: bool,
  ) -> io::Result<Self> {
    Ok(Self {
      inner: compio::net::UnixListener::from_std(listener)?,
      path,
      owner,
    })
  }
}

#[cfg(unix)]
impl Listener for UnixSocket {
  type Stream = compio::net::UnixStream;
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

/// What the accept loop does with each connection: serve HTTP on it or call a raw handler.
pub(crate) trait Serving<S>: 'static {
  /// What the listener speaks, for its startup log.
  fn name(&self) -> &'static str;

  /// Whether lifecycle signals report the listener as TLS.
  #[cfg(feature = "signals")]
  fn is_tls(&self) -> bool {
    false
  }

  /// Serves one connection and holds `lease` until it ends.
  fn serve<G: Send + 'static>(
    &self,
    stream: S,
    peer: Peer,
    lease: G,
  ) -> impl Future<Output = ()> + 'static;

  /// Asks every open connection to close gracefully.
  fn stop(&self) {}

  /// Waits for what outlives its connection, such as an upgraded session.
  fn drained(&self) -> impl Future<Output = ()> {
    async {}
  }

  /// Cancels what [`Self::drained`] waits for.
  fn abort(&self) {}
}

/// A `Tcp` listener's handler.
pub(crate) struct RawTcp(pub(crate) TcpHandler<Compio>);

/// A `RawUnix` listener's handler.
#[cfg(unix)]
pub(crate) struct RawUnix(pub(crate) UnixHandler<Compio>);

impl Serving<compio::net::TcpStream> for RawTcp {
  fn name(&self) -> &'static str {
    "raw TCP"
  }

  fn serve<G: Send + 'static>(
    &self,
    stream: compio::net::TcpStream,
    peer: Peer,
    lease: G,
  ) -> impl Future<Output = ()> + 'static {
    let handler = self.0.clone();
    async move {
      let _lease = lease;
      let Peer::Tcp(addr) = peer else { return };
      if let Err(err) = handler.call_local((stream, addr)).await {
        super::report(addr, &err);
      }
    }
  }
}

#[cfg(unix)]
impl Serving<compio::net::UnixStream> for RawUnix {
  fn name(&self) -> &'static str {
    "raw Unix"
  }

  fn serve<G: Send + 'static>(
    &self,
    stream: compio::net::UnixStream,
    peer: Peer,
    lease: G,
  ) -> impl Future<Output = ()> + 'static {
    let handler = self.0.clone();
    async move {
      let _lease = lease;
      let Peer::Unix(peer) = peer else { return };
      if let Err(err) = handler.call_local((stream, peer)).await {
        super::report("a Unix socket", &err);
      }
    }
  }
}

/// Serves `listener` until `stop` resolves, then drains for at most `config.drain_timeout`.
pub(crate) async fn accept_loop<L, H>(
  mut listener: L,
  serving: H,
  config: &ServerConfig,
  stop: impl Future<Output = ()>,
) -> Result<Drain, BoxError>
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
  let mut connections = FuturesUnordered::new();
  let mut stop = std::pin::pin!(stop);

  loop {
    let accept = std::pin::pin!(listener.accept());
    let (stream, peer, guard) = match futures_util::future::select(accept, stop.as_mut()).await {
      Either::Left((Ok(accepted), _)) => {
        backoff.reset();
        accepted
      }
      Either::Left((Err(err), _)) => {
        tracing::warn!("accept on {label} failed: {err}; backing off");
        let sleep = std::pin::pin!(backoff.sleep_and_grow());
        match futures_util::future::select(sleep, stop.as_mut()).await {
          Either::Left(_) => continue,
          Either::Right(_) => break,
        }
      }
      Either::Right(_) => break,
    };

    let permit = match &semaphore {
      Some(semaphore) => {
        let acquire = std::pin::pin!(semaphore.clone().acquire_owned());
        match futures_util::future::select(acquire, stop.as_mut()).await {
          Either::Left((Ok(permit), _)) => Some(permit),
          Either::Left((Err(_), _)) => continue,
          Either::Right(_) => break,
        }
      }
      None => None,
    };

    let connection = serving.serve(stream, peer, (guard, permit));
    connections.push(compio::runtime::spawn(connection));
    while connections.next().now_or_never().flatten().is_some() {}
  }

  tracing::debug!("{label}: shutting down, draining connections");
  serving.stop();
  let drained = compio::time::timeout(config.drain_timeout, async {
    while connections.next().await.is_some() {}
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
    for connection in connections {
      connection.cancel().await;
    }
    serving.drained().await;
  }

  listener.finish();
  #[cfg(feature = "signals")]
  signal_tx::emit_server_stopped(&label, listener.kind(), serving.is_tls()).await;
  Ok(drain)
}
