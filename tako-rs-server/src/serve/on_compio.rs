//! The accept loop every compio listener runs, one per listener on each worker thread.

use std::future::Future;
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use compio::io::AsyncRead;
use compio::io::AsyncWrite;
use compio::io::util::Splittable;
use compio_driver::ToSharedFd;
use futures_util::FutureExt;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tako_rs_core::router::Mode;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::Stage;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;

use super::HttpServing;
use super::Peer;
use super::stop::Stop;
use crate::ServerConfig;
use crate::backoff::Backoff;
use crate::server::backend::Compio;
use crate::server::handler::TcpHandler;
#[cfg(unix)]
use crate::server::handler::UnixHandler;
use crate::server::supervisor::Drain;
#[cfg(unix)]
use crate::unix_path::SocketFile;

mod socket;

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

/// A bound Unix socket and its path.
#[cfg(unix)]
pub(crate) struct UnixSocket {
  _file: Option<SocketFile>,
  inner: compio::net::UnixListener,
  path: PathBuf,
}

#[cfg(unix)]
impl UnixSocket {
  /// Takes a bound listener; must run inside the compio runtime that drives it.
  pub(crate) fn from_std(
    file: Option<SocketFile>,
    listener: std::os::unix::net::UnixListener,
    path: PathBuf,
  ) -> io::Result<Self> {
    Ok(Self {
      _file: file,
      inner: compio::net::UnixListener::from_std(listener)?,
      path,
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

  /// Asks every open connection to close gracefully, as far as the shutdown has come.
  fn stop(&self, _: Stage) {}

  /// Waits for what outlives its connection, such as an upgraded session.
  fn drained(&self) -> impl Future<Output = ()> {
    async {}
  }

  /// Cancels what [`Self::drained`] waits for.
  fn abort(&self) {}
}

impl<S: Stream, M: Mode> Serving<S> for Rc<HttpServing<M>> {
  fn name(&self) -> &'static str {
    self.protocol.name()
  }

  #[cfg(feature = "signals")]
  fn is_tls(&self) -> bool {
    self.protocol.is_tls()
  }

  fn serve<G: Send + 'static>(
    &self,
    stream: S,
    peer: Peer,
    lease: G,
  ) -> impl Future<Output = ()> + 'static {
    let serving = Rc::clone(self);
    async move {
      match socket::Socket::new(stream) {
        Ok(io) => super::connection::serve(serving, Leased::new(io, lease), peer).await,
        Err(err) => tracing::debug!("connection failed: {err}"),
      }
    }
  }

  fn stop(&self, stage: Stage) {
    self.enter(stage);
  }

  fn drained(&self) -> impl Future<Output = ()> {
    self.upgrades.join()
  }

  fn abort(&self) {
    self.upgrades.abort();
  }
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

/// Serves `listener` until `stop` resolves with the end of the shutdown, then drains for at most
/// `config.drain_timeout`.
pub(crate) async fn accept_loop<L, H>(
  mut listener: L,
  serving: H,
  config: &ServerConfig,
  stop: impl Future<Output = Instant>,
) -> Result<Drain, BoxError>
where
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
  let mut connections = FuturesUnordered::new();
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

    let connection = serving.serve(stream, peer, (guard, permit));
    connections.push(compio::runtime::spawn(connection));
    while connections.next().now_or_never().flatten().is_some() {}
  }

  tracing::debug!("{label}: shutting down, draining connections");
  drop(listener);
  let drained = compio::time::timeout(config.drain_timeout, async {
    let ended = async { while connections.next().await.is_some() {} };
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
    for connection in connections {
      connection.cancel().await;
    }
    serving.drained().await;
  }

  #[cfg(feature = "signals")]
  signal_tx::emit_server_stopped(&label, kind, serving.is_tls()).await;
  Ok(drain)
}
