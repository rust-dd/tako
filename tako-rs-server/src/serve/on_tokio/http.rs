//! HTTP on the connections a Tokio listener accepts.

use std::future::Future;
use std::io;
use std::sync::Arc;

use tako_rs_core::router::Locality;
use tako_rs_core::router::Mode;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::UpgradeSupervisor;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::Serving;
use crate::ServerConfig;
use crate::serve::Peer;
use crate::serve::Protocol;
use crate::serve::RouterHandle;
use crate::serve::Service;
use crate::serve::Settings;
use crate::serve::Wire;
use crate::serve::mode::ServeMode;
use crate::serve::serve_http;

/// What every HTTP connection of one listener shares.
pub(crate) struct HttpServing<M: Mode> {
  router: RouterHandle<M>,
  /// Its connections stay on the thread that accepted them.
  local: bool,
  protocol: Protocol,
  settings: Settings,
  #[cfg(feature = "tls")]
  acceptor: Option<tokio_rustls::TlsAcceptor>,
  upgrades: UpgradeSupervisor,
  /// Ends the handshakes and PROXY headers still being read once the listener stops.
  cancel: CancellationToken,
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

  fn start<Loc: Locality, G: Send + 'static>(
    &self,
    connections: &mut JoinSet<()>,
    connection: (S, Peer, G),
  ) {
    M::spawn_http::<Loc, _, _>(self, connections, connection);
  }

  fn stop(&self) {
    self.cancel.cancel();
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
  ) -> impl Future<Output = ()> + 'static
  where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    G: Send + 'static,
  {
    Arc::clone(self).connection(Leased::new(stream, lease), peer)
  }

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

  fn router(&self) -> RouterHandle<M> {
    crate::serve::connection_handle(&self.router, self.local)
  }

  async fn connection<S>(
    self: Arc<Self>,
    #[cfg_attr(
      not(any(feature = "proxy-protocol", feature = "http2")),
      allow(unused_mut)
    )]
    mut io: S,
    peer: Peer,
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
      // Boxed, or the task of every plain connection would be the size of the TLS state.
      #[cfg(feature = "tls")]
      Protocol::Tls(_) => Box::pin(self.tls(io, peer)).await,
      #[cfg(feature = "proxy-protocol")]
      Protocol::ProxyHttp1 => {
        let Peer::Tcp(proxy) = peer else {
          return;
        };
        let read = crate::proxy_protocol::read_proxy_protocol(&mut io);
        let header = tokio::select! {
          () = self.cancel.cancelled() => return,
          header = tokio::time::timeout(self.settings.proxy_read_timeout, read) => header,
        };
        match header {
          Ok(Ok(header)) => {
            let peer = Peer::Proxy {
              header: Box::new(header),
              proxy,
            };
            let settings = &self.settings;
            serve_http(io, Wire::Http1, peer, None, self.router(), settings).await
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
    let result = serve_http(io, wire, peer, None, self.router(), &self.settings).await;
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_closed(label, false, None).await;
    }
    result
  }

  #[cfg(feature = "tls")]
  async fn tls<S>(&self, io: S, peer: Peer) -> io::Result<()>
  where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  {
    let Some(acceptor) = &self.acceptor else {
      return Ok(());
    };
    let timeout = self.settings.tls_handshake_timeout;
    let handshake = tokio::select! {
      biased;
      () = self.cancel.cancelled() => return Ok(()),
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
    let tls = crate::serve::tls_info(stream.get_ref().1);
    let wire = Wire::from_alpn(tls.alpn.as_deref());

    #[cfg(feature = "signals")]
    let label = peer.signal_label();
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_opened(label, true, None).await;
    }
    let result = serve_http(stream, wire, peer, Some(tls), self.router(), &self.settings).await;
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_closed(label, true, None).await;
    }
    result
  }
}
