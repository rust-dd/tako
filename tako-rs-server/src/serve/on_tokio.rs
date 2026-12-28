//! The accept loop every Tokio listener runs, on the shared runtime or on a per-core worker.

use std::future::Future;
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;

use tako_rs_core::router::Router;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::UpgradeSupervisor;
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
use super::Protocol;
use super::Settings;
use super::Wire;
use super::serve_http;
use crate::ServerConfig;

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
}

#[cfg(unix)]
impl UnixSocket {
  /// Binds `path`, replacing a stale socket file; `@`-prefixed paths are Linux abstract names.
  pub(crate) fn bind(path: PathBuf) -> io::Result<Self> {
    let listener = crate::unix_path::bind_listener(&path)?;
    listener.set_nonblocking(true)?;
    Ok(Self {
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

  fn finish(&self) {
    if !crate::unix_path::is_abstract_path(&self.path) {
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

/// Validates `config`, sets the router up, and serves `listener` on the shared runtime.
pub(crate) async fn run<L: Listener>(
  listener: L,
  router: tako_rs_core::router::Router,
  protocol: Protocol,
  stop: impl Future<Output = ()>,
  config: ServerConfig,
  upgrades: UpgradeSupervisor,
) -> Result<(), BoxError> {
  config.validate()?;
  #[cfg(feature = "tako-tracing")]
  tako_rs_core::tracing::init_tracing();
  #[cfg(feature = "plugins")]
  router.setup_plugins_once()?;
  let router = Arc::new(router);
  accept_loop(
    listener,
    router,
    protocol,
    &config,
    stop,
    upgrades,
    Spawn::Shared,
  )
  .await
}

/// Serves `listener` until `stop` resolves, then drains for at most `config.drain_timeout`.
pub(crate) async fn accept_loop<L: Listener>(
  mut listener: L,
  router: Arc<Router>,
  protocol: Protocol,
  config: &ServerConfig,
  stop: impl Future<Output = ()>,
  upgrades: UpgradeSupervisor,
  spawn: Spawn,
) -> Result<(), BoxError> {
  let label = listener.label();
  #[cfg(feature = "signals")]
  signal_tx::emit_server_started(&label, listener.kind(), protocol.is_tls()).await;
  tracing::debug!(
    "Tako {} listening on {} {label}",
    protocol.name(),
    listener.kind()
  );

  let settings = Settings::new(config, upgrades.registry());
  let serving = Arc::new(Serving::new(router, protocol, settings));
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

    let io = Leased::new(stream, (guard, permit));
    let connection = Arc::clone(&serving).serve(io, peer, cancel.clone());
    match spawn {
      Spawn::Shared => connections.spawn(connection),
      Spawn::Local => connections.spawn_local(connection),
    };
    while connections.try_join_next().is_some() {}
  }

  tracing::info!("{label}: shutting down, draining connections");
  cancel.cancel();
  serving.settings.stopping.trigger();
  upgrades.trigger();
  let drain = tokio::time::timeout(config.drain_timeout, async {
    while connections.join_next().await.is_some() {}
    upgrades.join().await;
  });
  if drain.await.is_err() {
    tracing::warn!(
      "{label}: drain timeout ({:?}) exceeded, aborting {} connections",
      config.drain_timeout,
      connections.len()
    );
    upgrades.abort();
    connections.shutdown().await;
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
  acceptor: Option<tokio_rustls::TlsAcceptor>,
}

impl Serving {
  fn new(router: Arc<Router>, protocol: Protocol, settings: Settings) -> Self {
    Self {
      router,
      #[cfg(feature = "tls")]
      // Each listener gets its own config copy so handshakes do not share one reference count.
      acceptor: match &protocol {
        Protocol::Tls(config) => Some(tokio_rustls::TlsAcceptor::from(Arc::new(
          (**config).clone(),
        ))),
        _ => None,
      },
      protocol,
      settings,
    }
  }

  async fn serve<S>(
    self: Arc<Self>,
    #[cfg_attr(not(feature = "proxy-protocol"), allow(unused_mut))] mut io: S,
    peer: Peer,
    #[cfg_attr(
      not(any(feature = "tls", feature = "proxy-protocol")),
      allow(unused_variables)
    )]
    cancel: CancellationToken,
  ) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  {
    let result = match &self.protocol {
      Protocol::Http1 => self.plain(io, Wire::Http1, peer).await,
      #[cfg(feature = "http2")]
      Protocol::H2c => self.plain(io, Wire::H2, peer).await,
      #[cfg(feature = "tls")]
      Protocol::Tls(_) => self.tls(io, peer, &cancel).await,
      #[cfg(feature = "proxy-protocol")]
      Protocol::ProxyHttp1 => {
        let Peer::Tcp(proxy) = peer else {
          return;
        };
        let read = crate::proxy_protocol::read_proxy_protocol(&mut io);
        let header = tokio::select! {
          () = cancel.cancelled() => return,
          header = tokio::time::timeout(self.settings.proxy_read_timeout, read) => header,
        };
        match header {
          Ok(Ok(header)) => {
            let peer = Peer::Proxy {
              header: Box::new(header),
              proxy,
            };
            let settings = &self.settings;
            let sleep = tokio::time::sleep;
            serve_http(io, Wire::Http1, peer, None, &self.router, settings, sleep).await
          }
          Ok(Err(err)) => {
            tracing::warn!("invalid PROXY protocol header from {proxy}: {err}");
            return;
          }
          Err(_) => {
            tracing::warn!("PROXY protocol header from {proxy} timed out");
            return;
          }
        }
      }
    };
    if let Err(err) = result {
      tracing::debug!("connection failed: {err}");
    }
  }

  async fn plain<S>(&self, io: S, wire: Wire, peer: Peer) -> io::Result<()>
  where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  {
    #[cfg(feature = "signals")]
    let label = peer.signal_label();
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_opened(label, false, None).await;
    }
    let sleep = tokio::time::sleep;
    let result = serve_http(io, wire, peer, None, &self.router, &self.settings, sleep).await;
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_closed(label, false, None).await;
    }
    result
  }

  #[cfg(feature = "tls")]
  async fn tls<S>(&self, io: S, peer: Peer, cancel: &CancellationToken) -> io::Result<()>
  where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  {
    let Some(acceptor) = &self.acceptor else {
      return Ok(());
    };
    let timeout = self.settings.tls_handshake_timeout;
    let handshake = tokio::select! {
      biased;
      () = cancel.cancelled() => return Ok(()),
      result = tokio::time::timeout(timeout, acceptor.accept(io)) => result,
    };
    let stream = match handshake {
      Ok(Ok(stream)) => stream,
      Ok(Err(err)) => {
        tracing::debug!("TLS handshake failed: {err}");
        return Ok(());
      }
      Err(_) => {
        tracing::warn!("TLS handshake timed out after {timeout:?}");
        return Ok(());
      }
    };
    let (_, session) = stream.get_ref();
    let alpn = session.alpn_protocol().map(bytes::Bytes::copy_from_slice);
    let wire = Wire::from_alpn(alpn.as_deref());
    let tls = tako_rs_core::conn_info::TlsInfo {
      alpn,
      sni: session.server_name().map(Arc::<str>::from),
      version: session.protocol_version().map(tls_version),
    };

    #[cfg(feature = "signals")]
    let label = peer.signal_label();
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_opened(label, true, None).await;
    }
    let sleep = tokio::time::sleep;
    let result = serve_http(
      stream,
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

#[cfg(feature = "tls")]
fn tls_version(version: rustls::ProtocolVersion) -> &'static str {
  match version {
    rustls::ProtocolVersion::TLSv1_3 => "TLSv1.3",
    rustls::ProtocolVersion::TLSv1_2 => "TLSv1.2",
    rustls::ProtocolVersion::TLSv1_1 => "TLSv1.1",
    rustls::ProtocolVersion::TLSv1_0 => "TLSv1.0",
    _ => "unknown",
  }
}
