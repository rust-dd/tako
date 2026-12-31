//! HTTP on the connections of a listener, whichever runtime accepted them.

use std::fs::File;
use std::io;
#[cfg(feature = "proxy-protocol")]
use std::net::SocketAddr;
use std::ops::Deref;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use tako_rs_core::router::Mode;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::SendFile;
use tako_rs_core::server_support::Stage;
use tako_rs_core::server_support::UpgradeSupervisor;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio_util::sync::CancellationToken;

use super::Peer;
use super::Protocol;
use super::ResetOnDrop;
use super::RouterHandle;
use super::Service;
use super::Settings;
use super::Wire;
use super::connection_handle;
use super::serve_http;
#[cfg(feature = "http2")]
use super::sniff::Prefixed;
use crate::ServerConfig;

/// An accepted connection behind Tokio's I/O traits, to which Compio's sockets are adapted.
pub(crate) trait Connection:
  AsyncRead + AsyncWrite + ResetOnDrop + Unpin + Send + 'static
{
  /// Whether [`Self::poll_send_file`] sends anything.
  const SENDS_FILES: bool = false;

  /// See [`SendFile`].
  fn poll_send_file(
    &self,
    _cx: &mut Context<'_>,
    _file: &File,
    _start: u64,
    _len: usize,
  ) -> Poll<Option<usize>> {
    Poll::Ready(None)
  }
}

impl<S: Connection, L: Send + 'static> Connection for Leased<S, L>
where
  Self: Unpin,
{
  const SENDS_FILES: bool = S::SENDS_FILES;

  fn poll_send_file(
    &self,
    cx: &mut Context<'_>,
    file: &File,
    start: u64,
    len: usize,
  ) -> Poll<Option<usize>> {
    self.get_ref().poll_send_file(cx, file, start, len)
  }
}

#[cfg(feature = "http2")]
impl<S: Connection> Connection for Prefixed<S> {
  const SENDS_FILES: bool = S::SENDS_FILES;

  fn poll_send_file(
    &self,
    cx: &mut Context<'_>,
    file: &File,
    start: u64,
    len: usize,
  ) -> Poll<Option<usize>> {
    self.get_ref().poll_send_file(cx, file, start, len)
  }
}

fn send_file<S: Connection>() -> Option<SendFile<S>> {
  S::SENDS_FILES.then_some(S::poll_send_file)
}

/// What every HTTP connection of one listener shares.
pub(crate) struct HttpServing<M: Mode> {
  router: RouterHandle<M>,
  /// Its connections stay on the thread that accepted them.
  local: bool,
  pub(super) protocol: Protocol,
  settings: Settings,
  #[cfg(feature = "tls")]
  acceptor: Option<tokio_rustls::TlsAcceptor>,
  pub(super) upgrades: UpgradeSupervisor,
  /// Ends the waits for a handshake, a PROXY header or a first request at [`Stage::Closing`].
  cancel: CancellationToken,
}

impl<M: Mode> HttpServing<M> {
  /// A listener's serving state; `local` when its connections stay on this thread.
  pub(crate) fn new(service: Service<M>, config: &ServerConfig, local: bool) -> Self {
    let Service {
      router,
      protocol,
      alt_svc,
      upgrades,
    } = service;
    let alt_svc = alt_svc.filter(|_| protocol.is_tls());
    Self {
      router: Arc::new(router),
      local,
      #[cfg(feature = "tls")]
      // Each listener gets its own config copy so handshakes do not share one reference count.
      acceptor: if let Protocol::Tls(config) = &protocol {
        Some(tokio_rustls::TlsAcceptor::from(Arc::new((**config).clone())))
      } else {
        None
      },
      protocol,
      settings: Settings::new(config, upgrades.registry(), alt_svc),
      upgrades,
      cancel: CancellationToken::new(),
    }
  }

  /// Asks every open connection to close gracefully, as far as the shutdown has come.
  pub(super) fn enter(&self, stage: Stage) {
    if stage == Stage::Closing {
      self.cancel.cancel();
    }
    self.settings.stopping.enter(stage);
    self.upgrades.trigger();
  }

  fn router(&self) -> RouterHandle<M> {
    connection_handle(&self.router, self.local)
  }

  async fn plain<S: Connection>(&self, io: S, wire: Wire, peer: Peer) -> io::Result<()> {
    #[cfg(feature = "signals")]
    let addr = peer.signal_addr();
    #[cfg(feature = "signals")]
    if let Some(addr) = addr {
      signal_tx::emit_connection_opened(addr, false, None).await;
    }
    let result = serve_http(
      io,
      send_file(),
      wire,
      peer,
      None,
      self.router(),
      &self.settings,
    )
    .await;
    #[cfg(feature = "signals")]
    if let Some(addr) = addr {
      signal_tx::emit_connection_closed(addr, false, None).await;
    }
    result
  }

  #[cfg(feature = "tls")]
  async fn tls<S: Connection>(&self, io: S, peer: Peer) -> io::Result<()> {
    let Some(acceptor) = &self.acceptor else {
      return Ok(());
    };
    let timeout = self.settings.tls_handshake_timeout;
    let Some((stream, tls)) = super::tls::handshake(acceptor, io, timeout, &self.cancel).await
    else {
      return Ok(());
    };
    let wire = Wire::from_alpn(tls.alpn.as_deref());

    #[cfg(feature = "signals")]
    let addr = peer.signal_addr();
    #[cfg(feature = "signals")]
    if let Some(addr) = addr {
      signal_tx::emit_connection_opened(addr, true, None).await;
    }
    let result = serve_http(
      stream,
      None,
      wire,
      peer,
      Some(tls),
      self.router(),
      &self.settings,
    )
    .await;
    #[cfg(feature = "signals")]
    if let Some(addr) = addr {
      signal_tx::emit_connection_closed(addr, true, None).await;
    }
    result
  }

  /// Reads the PROXY header in front of the first request; `None` closes the connection.
  #[cfg(feature = "proxy-protocol")]
  async fn proxy_header<S: Connection>(
    &self,
    io: &mut S,
    proxy: SocketAddr,
  ) -> Option<crate::proxy_protocol::ProxyHeader> {
    let read = crate::proxy_protocol::read_proxy_protocol(io);
    let header = tokio::select! {
      biased;
      () = self.cancel.cancelled() => return None,
      header = tako_rs_core::rt::timeout(self.settings.proxy_read_timeout, read) => header,
    };
    match header {
      Ok(Ok(header)) => Some(header),
      Ok(Err(err)) => {
        tracing::warn!("invalid PROXY protocol header from {proxy}: {err}");
        None
      }
      Err(_) => {
        tracing::warn!("PROXY protocol header from {proxy} timed out");
        None
      }
    }
  }
}

/// Serves one connection; `serving` is an `Rc` where connections never leave their thread, and an
/// `Arc` elsewhere.
pub(super) async fn serve<M: Mode, S: Connection>(
  serving: impl Deref<Target = HttpServing<M>>,
  #[cfg_attr(
    not(any(feature = "proxy-protocol", feature = "http2")),
    allow(unused_mut)
  )]
  mut io: S,
  peer: Peer,
) {
  let serving = &*serving;
  let result = match &serving.protocol {
    Protocol::Http1 => serving.plain(io, Wire::Http1, peer).await,
    #[cfg(feature = "http2")]
    Protocol::Http => {
      let sniffed = super::sniff_http(&mut io, &serving.settings, &serving.cancel).await;
      let Some((wire, prefix)) = sniffed else {
        return;
      };
      serving.plain(Prefixed::new(prefix, io), wire, peer).await
    }
    #[cfg(feature = "http2")]
    Protocol::H2c => serving.plain(io, Wire::H2, peer).await,
    // Boxed, or the task of every plain connection would be the size of the TLS state.
    #[cfg(feature = "tls")]
    Protocol::Tls(_) => Box::pin(serving.tls(io, peer)).await,
    #[cfg(feature = "proxy-protocol")]
    Protocol::ProxyHttp1 => {
      let Peer::Tcp(proxy) = peer else {
        return;
      };
      let Some(header) = serving.proxy_header(&mut io, proxy).await else {
        return;
      };
      let peer = Peer::Proxy { header, proxy };
      serving.plain(io, Wire::Http1, peer).await
    }
  };
  if let Err(err) = result {
    tracing::debug!("connection failed: {err}");
  }
}
