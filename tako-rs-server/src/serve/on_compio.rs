//! The accept loop every compio listener runs, one per listener on each worker thread.

use std::future::Future;
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;

use compio::io::AsyncRead;
use compio::io::AsyncWrite;
use compio::io::util::Splittable;
use cyper_core::HyperStream;
use futures_util::FutureExt;
use futures_util::StreamExt;
use futures_util::future::Either;
use futures_util::stream::FuturesUnordered;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::UpgradeSupervisor;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tako_rs_core::types::BoxError;
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tokio_util::sync::CancellationToken;

use super::Peer;
use super::Protocol;
use super::Service;
use super::Settings;
use super::Wire;
use super::serve_http;
use crate::ServerConfig;

/// A compio listener the accept loop can drive.
pub(crate) trait Listener {
  type Stream: Splittable + AsyncRead + AsyncWrite + 'static;

  /// Label for logs and lifecycle signals: an address or a path.
  fn label(&self) -> String;

  /// Transport name reported with `server.started` and `server.stopped`.
  fn kind(&self) -> &'static str;

  fn accept(&self) -> impl Future<Output = io::Result<(Self::Stream, Peer)>>;

  /// Runs once after the last connection drained.
  fn finish(&self) {}
}

impl Listener for compio::net::TcpListener {
  type Stream = compio::net::TcpStream;

  fn label(&self) -> String {
    self
      .local_addr()
      .map_or_else(|_| "tcp".to_owned(), |addr| addr.to_string())
  }

  fn kind(&self) -> &'static str {
    "tcp"
  }

  async fn accept(&self) -> io::Result<(Self::Stream, Peer)> {
    let (stream, addr) = compio::net::TcpListener::accept(self).await?;
    let _ = stream.set_nodelay(true);
    Ok((stream, Peer::Tcp(addr)))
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

  fn label(&self) -> String {
    self.path.display().to_string()
  }

  fn kind(&self) -> &'static str {
    "unix"
  }

  async fn accept(&self) -> io::Result<(Self::Stream, Peer)> {
    let (stream, addr) = self.inner.accept().await?;
    let peer = tako_rs_core::conn_info::UnixPeerAddr {
      path: addr.as_pathname().map(std::path::Path::to_path_buf),
    };
    Ok((stream, Peer::Unix(peer)))
  }

  fn finish(&self) {
    if self.owner && !crate::unix_path::is_abstract_path(&self.path) {
      let _ = std::fs::remove_file(&self.path);
    }
  }
}

/// Serves `listener` until `stop` resolves, then drains for at most `config.drain_timeout`.
pub(crate) async fn accept_loop<L>(
  listener: L,
  service: Service,
  config: &ServerConfig,
  stop: impl Future<Output = ()>,
  upgrades: UpgradeSupervisor,
) -> Result<(), BoxError>
where
  L: Listener,
  <L::Stream as Splittable>::ReadHalf: AsyncRead + Unpin,
  <L::Stream as Splittable>::WriteHalf: AsyncWrite + Unpin,
{
  let Service {
    router,
    protocol,
    alt_svc,
  } = service;
  let label = listener.label();
  #[cfg(feature = "signals")]
  signal_tx::emit_server_started(&label, listener.kind(), protocol.is_tls()).await;
  tracing::debug!(
    "Tako {} listening on {} {label}",
    protocol.name(),
    listener.kind()
  );

  let mut settings = Settings::new(config, upgrades.registry());
  if protocol.is_tls() {
    settings.alt_svc = alt_svc;
  }
  let serving = std::rc::Rc::new(Serving::new(router, protocol, settings));
  let semaphore = config
    .max_connections
    .map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
  let mut backoff = config.accept_backoff;
  let cancel = CancellationToken::new();
  let mut connections = FuturesUnordered::new();
  let mut stop = std::pin::pin!(stop);

  loop {
    let accept = std::pin::pin!(listener.accept());
    let (stream, peer) = match futures_util::future::select(accept, stop.as_mut()).await {
      Either::Left((Ok(accepted), _)) => {
        backoff.reset();
        accepted
      }
      Either::Left((Err(err), _)) => {
        tracing::warn!("accept on {label} failed: {err}; backing off");
        let sleep = std::pin::pin!(compio::time::sleep(backoff.current_and_grow()));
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

    let serving = std::rc::Rc::clone(&serving);
    let cancel = cancel.clone();
    connections.push(compio::runtime::spawn(async move {
      serving.serve(stream, peer, permit, cancel).await;
    }));
    while connections.next().now_or_never().flatten().is_some() {}
  }

  tracing::debug!("{label}: shutting down, draining connections");
  cancel.cancel();
  serving.settings.stopping.trigger();
  upgrades.trigger();
  let drain = compio::time::timeout(config.drain_timeout, async {
    while connections.next().await.is_some() {}
    upgrades.join().await;
  });
  if drain.await.is_err() {
    tracing::warn!("{label}: drain timeout exceeded, cancelling remaining connections");
    upgrades.abort();
    for connection in connections {
      connection.cancel().await;
    }
    upgrades.join().await;
  }

  listener.finish();
  #[cfg(feature = "signals")]
  signal_tx::emit_server_stopped(&label, listener.kind(), serving.protocol.is_tls()).await;
  Ok(())
}

/// What every connection of one listener shares.
struct Serving {
  router: Arc<Router>,
  protocol: Protocol,
  settings: Settings,
  #[cfg(feature = "tls")]
  acceptor: Option<compio::tls::TlsAcceptor>,
}

impl Serving {
  fn new(router: Arc<Router>, protocol: Protocol, settings: Settings) -> Self {
    Self {
      router,
      #[cfg(feature = "tls")]
      // Each listener gets its own config copy so handshakes do not share one reference count.
      acceptor: match &protocol {
        Protocol::Tls(config) => Some(compio::tls::TlsAcceptor::from(Arc::new(
          (**config).clone(),
        ))),
        _ => None,
      },
      protocol,
      settings,
    }
  }

  async fn serve<S>(
    &self,
    #[cfg_attr(not(feature = "proxy-protocol"), allow(unused_mut))] mut stream: S,
    peer: Peer,
    permit: Option<OwnedSemaphorePermit>,
    #[cfg_attr(
      not(any(feature = "tls", feature = "proxy-protocol")),
      allow(unused_variables)
    )]
    cancel: CancellationToken,
  ) where
    S: Splittable + AsyncRead + AsyncWrite + 'static,
    S::ReadHalf: AsyncRead + Unpin,
    S::WriteHalf: AsyncWrite + Unpin,
  {
    let result = match &self.protocol {
      Protocol::Http1 => self.plain(stream, Wire::Http1, peer, permit).await,
      #[cfg(feature = "http2")]
      Protocol::Http => {
        let mut io = Leased::new(HyperStream::new_plain(stream).compat(), permit);
        let Some((wire, prefix)) = super::sniff_http(&mut io, &self.settings).await else {
          return;
        };
        self
          .served(super::sniff::Prefixed::new(prefix, io), wire, peer)
          .await
      }
      #[cfg(feature = "http2")]
      Protocol::H2c => self.plain(stream, Wire::H2, peer, permit).await,
      #[cfg(feature = "tls")]
      Protocol::Tls(_) => self.tls(stream, peer, permit, &cancel).await,
      #[cfg(feature = "proxy-protocol")]
      Protocol::ProxyHttp1 => {
        let Peer::Tcp(proxy) = peer else {
          return;
        };
        let header = {
          let read = std::pin::pin!(compio::time::timeout(
            self.settings.proxy_read_timeout,
            crate::proxy_protocol::read_proxy_protocol(&mut stream),
          ));
          let cancelled = std::pin::pin!(cancel.cancelled());
          match futures_util::future::select(cancelled, read).await {
            Either::Left(_) => return,
            Either::Right((Ok(Ok(header)), _)) => header,
            Either::Right((Ok(Err(err)), _)) => {
              tracing::warn!("invalid PROXY protocol header from {proxy}: {err}");
              return;
            }
            Either::Right((Err(_), _)) => {
              tracing::warn!("PROXY protocol header from {proxy} timed out");
              return;
            }
          }
        };
        let peer = Peer::Proxy {
          header: Box::new(header),
          proxy,
        };
        let io = Leased::new(HyperStream::new_plain(stream).compat(), permit);
        let sleep = compio::time::sleep;
        serve_http(
          io,
          Wire::Http1,
          peer,
          None,
          &self.router,
          &self.settings,
          sleep,
        )
        .await
      }
    };
    if let Err(err) = result {
      tracing::debug!("connection failed: {err}");
    }
  }

  async fn plain<S>(
    &self,
    stream: S,
    wire: Wire,
    peer: Peer,
    permit: Option<OwnedSemaphorePermit>,
  ) -> io::Result<()>
  where
    S: Splittable + AsyncRead + AsyncWrite + 'static,
    S::ReadHalf: AsyncRead + Unpin,
    S::WriteHalf: AsyncWrite + Unpin,
  {
    let io = Leased::new(HyperStream::new_plain(stream).compat(), permit);
    self.served(io, wire, peer).await
  }

  /// Serves cleartext HTTP on a connection already adapted to Tokio's I/O traits.
  async fn served<S>(&self, io: S, wire: Wire, peer: Peer) -> io::Result<()>
  where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
  {
    #[cfg(feature = "signals")]
    let label = peer.signal_label();
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_opened(label, false, None).await;
    }
    let sleep = compio::time::sleep;
    let result = serve_http(io, wire, peer, None, &self.router, &self.settings, sleep).await;
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_closed(label, false, None).await;
    }
    result
  }

  #[cfg(feature = "tls")]
  async fn tls<S>(
    &self,
    stream: S,
    peer: Peer,
    permit: Option<OwnedSemaphorePermit>,
    cancel: &CancellationToken,
  ) -> io::Result<()>
  where
    S: Splittable + AsyncRead + AsyncWrite + 'static,
    S::ReadHalf: AsyncRead + Unpin,
    S::WriteHalf: AsyncWrite + Unpin,
  {
    let Some(acceptor) = &self.acceptor else {
      return Ok(());
    };
    let timeout = self.settings.tls_handshake_timeout;
    let handshake = std::pin::pin!(compio::time::timeout(timeout, acceptor.accept(stream)));
    let cancelled = std::pin::pin!(cancel.cancelled());
    let stream = match futures_util::future::select(cancelled, handshake).await {
      Either::Left(_) => return Ok(()),
      Either::Right((Ok(Ok(stream)), _)) => stream,
      Either::Right((Ok(Err(err)), _)) => {
        tracing::debug!("TLS handshake failed: {err}");
        return Ok(());
      }
      Either::Right((Err(_), _)) => {
        tracing::warn!("TLS handshake timed out after {timeout:?}");
        return Ok(());
      }
    };
    let alpn = stream
      .negotiated_alpn()
      .map(|alpn| bytes::Bytes::copy_from_slice(&alpn));
    let wire = Wire::from_alpn(alpn.as_deref());
    let tls = tako_rs_core::conn_info::TlsInfo {
      alpn,
      sni: None,
      version: None,
    };

    #[cfg(feature = "signals")]
    let label = peer.signal_label();
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_opened(label, true, None).await;
    }
    let io = Leased::new(HyperStream::new_tls(stream).compat(), permit);
    let sleep = compio::time::sleep;
    let result = serve_http(
      io,
      wire,
      peer,
      Some(tls),
      &self.router,
      &self.settings,
      sleep,
    )
    .await;
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_closed(label, true, None).await;
    }
    result
  }
}
