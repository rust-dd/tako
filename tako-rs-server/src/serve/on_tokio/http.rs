//! HTTP on the connections a Tokio listener accepts.

use std::future::Future;
use std::io;
use std::sync::Arc;

use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::UpgradeSupervisor;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::Serving;
use super::Spawn;
use crate::ServerConfig;
use crate::serve::Peer;
use crate::serve::Protocol;
use crate::serve::Service;
use crate::serve::Settings;
use crate::serve::Wire;
use crate::serve::mode::ServeMode;
use crate::serve::serve_http;

/// What every HTTP connection of one listener shares.
pub(crate) struct HttpServing<M: Mode> {
  router: Arc<Router<M>>,
  protocol: Protocol,
  settings: Settings,
  #[cfg(feature = "tls")]
  acceptor: Option<tokio_rustls::TlsAcceptor>,
  upgrades: UpgradeSupervisor,
}

impl<S, M> Serving<S> for Arc<HttpServing<M>>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  M: ServeMode,
{
  fn name(&self) -> &'static str {
    self.protocol.name()
  }

  #[cfg(feature = "signals")]
  fn is_tls(&self) -> bool {
    self.protocol.is_tls()
  }

  fn start<G: Send + 'static>(
    &self,
    connections: &mut JoinSet<()>,
    spawn: Spawn,
    connection: (S, Peer, G),
    cancel: &CancellationToken,
  ) {
    M::spawn_http(self, connections, spawn, connection, cancel);
  }

  fn stop(&self) {
    self.settings.stopping.trigger();
    self.upgrades.trigger();
  }

  fn drained(&self) -> impl Future<Output = ()> + Send {
    self.upgrades.join()
  }

  fn abort(&self) {
    self.upgrades.abort();
  }
}

impl<M: Mode> HttpServing<M> {
  /// Serves one connection, holding `lease` until it ends.
  pub(crate) fn serve<S, G>(
    self: &Arc<Self>,
    stream: S,
    peer: Peer,
    lease: G,
    cancel: &CancellationToken,
  ) -> impl Future<Output = ()> + 'static
  where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: Send + 'static,
  {
    Arc::clone(self).connection(Leased::new(stream, lease), peer, cancel.clone())
  }

  pub(crate) fn new(service: Service<M>, config: &ServerConfig) -> Self {
    let Service {
      router,
      protocol,
      alt_svc,
      upgrades,
    } = service;
    let alt_svc = alt_svc.filter(|_| protocol.is_tls());
    Self {
      router,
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
    }
  }

  async fn connection<S>(
    self: Arc<Self>,
    #[cfg_attr(
      not(any(feature = "proxy-protocol", feature = "http2")),
      allow(unused_mut)
    )]
    mut io: S,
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
      Protocol::Http => match crate::serve::sniff_http(&mut io, &self.settings).await {
        Some((wire, prefix)) => {
          let io = crate::serve::sniff::Prefixed::new(prefix, io);
          self.plain(io, wire, peer).await
        }
        None => return,
      },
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
            serve_http(io, Wire::Http1, peer, None, &self.router, settings).await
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
    let result = serve_http(io, wire, peer, None, &self.router, &self.settings).await;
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
    let result = serve_http(stream, wire, peer, Some(tls), &self.router, &self.settings).await;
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
