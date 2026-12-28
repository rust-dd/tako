//! HTTP on the connections a compio listener accepts.

use std::future::Future;
use std::io;
use std::rc::Rc;
use std::sync::Arc;

use compio::io::AsyncRead;
use compio::io::AsyncWrite;
use compio::io::util::Splittable;
use cyper_core::HyperStream;
#[cfg(any(feature = "tls", feature = "proxy-protocol"))]
use futures_util::future::Either;
#[cfg(feature = "tls")]
use tako_rs_core::conn_info::TlsInfo;
use tako_rs_core::router::Mode;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::UpgradeSupervisor;
#[cfg(feature = "signals")]
use tako_rs_core::signals::transport as signal_tx;
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tokio_util::sync::CancellationToken;

use super::Serving;
use crate::ServerConfig;
use crate::serve::Peer;
use crate::serve::Protocol;
use crate::serve::RouterHandle;
use crate::serve::Service;
use crate::serve::Settings;
use crate::serve::Wire;
use crate::serve::serve_http;

/// What every HTTP connection of one listener shares.
pub(crate) struct HttpServing<M: Mode> {
  router: RouterHandle<M>,
  protocol: Protocol,
  settings: Settings,
  #[cfg(feature = "tls")]
  tls: Option<Arc<rustls::ServerConfig>>,
  upgrades: UpgradeSupervisor,
  /// Ends the handshakes and PROXY headers still being read once the listener stops.
  cancel: CancellationToken,
}

impl<S, M: Mode> Serving<S> for Rc<HttpServing<M>>
where
  S: Splittable + AsyncRead + AsyncWrite + 'static,
  S::ReadHalf: AsyncRead + Unpin,
  S::WriteHalf: AsyncWrite + Unpin,
{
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
    Rc::clone(self).connection(stream, peer, lease)
  }

  fn stop(&self) {
    self.cancel.cancel();
    self.settings.stopping.trigger();
    self.upgrades.trigger();
  }

  fn drained(&self) -> impl Future<Output = ()> {
    self.upgrades.join()
  }

  fn abort(&self) {
    self.upgrades.abort();
  }
}

impl<M: Mode> HttpServing<M> {
  pub(crate) fn new(service: Service<M>, config: &ServerConfig) -> Self {
    let Service {
      router,
      protocol,
      alt_svc,
      upgrades,
    } = service;
    let alt_svc = alt_svc.filter(|_| protocol.is_tls());
    Self {
      // A compio worker's connections stay on it, so they all share this handle's count.
      router: Arc::new(router),
      #[cfg(feature = "tls")]
      // Each listener gets its own config copy so handshakes do not share one reference count.
      tls: if let Protocol::Tls(config) = &protocol {
        Some(Arc::new((**config).clone()))
      } else {
        None
      },
      protocol,
      settings: Settings::new(config, upgrades.registry(), alt_svc),
      upgrades,
      cancel: CancellationToken::new(),
    }
  }

  async fn connection<S, G>(
    self: Rc<Self>,
    #[cfg_attr(not(feature = "proxy-protocol"), allow(unused_mut))] mut stream: S,
    peer: Peer,
    lease: G,
  ) where
    S: Splittable + AsyncRead + AsyncWrite + 'static,
    S::ReadHalf: AsyncRead + Unpin,
    S::WriteHalf: AsyncWrite + Unpin,
    G: Send + 'static,
  {
    let result = match &self.protocol {
      Protocol::Http1 => self.plain(stream, Wire::Http1, peer, lease).await,
      #[cfg(feature = "http2")]
      Protocol::Http => {
        let mut io = Leased::new(HyperStream::new_plain(stream).compat(), lease);
        let Some((wire, prefix)) = crate::serve::sniff_http(&mut io, &self.settings).await else {
          return;
        };
        self
          .served(crate::serve::sniff::Prefixed::new(prefix, io), wire, peer)
          .await
      }
      #[cfg(feature = "http2")]
      Protocol::H2c => self.plain(stream, Wire::H2, peer, lease).await,
      // Boxed, or the task of every plain connection would be the size of the TLS state.
      #[cfg(feature = "tls")]
      Protocol::Tls(_) => Box::pin(self.tls(stream, peer, lease)).await,
      #[cfg(feature = "proxy-protocol")]
      Protocol::ProxyHttp1 => {
        let Peer::Tcp(proxy) = peer else {
          return;
        };
        let header = {
          let read = std::pin::pin!(compio::time::timeout(
            self.settings.proxy_read_timeout,
            crate::proxy_protocol::read_proxy_protocol_compio(&mut stream),
          ));
          let cancelled = std::pin::pin!(self.cancel.cancelled());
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
        let io = Leased::new(HyperStream::new_plain(stream).compat(), lease);
        serve_http(
          io,
          Wire::Http1,
          peer,
          None,
          Arc::clone(&self.router),
          &self.settings,
        )
        .await
      }
    };
    if let Err(err) = result {
      tracing::debug!("connection failed: {err}");
    }
  }

  async fn plain<S, G>(&self, stream: S, wire: Wire, peer: Peer, lease: G) -> io::Result<()>
  where
    S: Splittable + AsyncRead + AsyncWrite + 'static,
    S::ReadHalf: AsyncRead + Unpin,
    S::WriteHalf: AsyncWrite + Unpin,
    G: Send + 'static,
  {
    let io = Leased::new(HyperStream::new_plain(stream).compat(), lease);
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
    let result = serve_http(
      io,
      wire,
      peer,
      None,
      Arc::clone(&self.router),
      &self.settings,
    )
    .await;
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_closed(label, false, None).await;
    }
    result
  }

  #[cfg(feature = "tls")]
  async fn tls<S, G>(&self, stream: S, peer: Peer, lease: G) -> io::Result<()>
  where
    S: Splittable + AsyncRead + AsyncWrite + 'static,
    S::ReadHalf: AsyncRead + Unpin,
    S::WriteHalf: AsyncWrite + Unpin,
    G: Send + 'static,
  {
    let Some(config) = &self.tls else {
      return Ok(());
    };
    let timeout = self.settings.tls_handshake_timeout;
    let handshake = std::pin::pin!(compio::time::timeout(timeout, handshake(stream, config)));
    let cancelled = std::pin::pin!(self.cancel.cancelled());
    let (stream, mut tls) = match futures_util::future::select(cancelled, handshake).await {
      Either::Left(_) => return Ok(()),
      Either::Right((Ok(Ok(handshaken)), _)) => handshaken,
      Either::Right((Ok(Err(err)), _)) => {
        tracing::debug!("TLS handshake failed: {err}");
        return Ok(());
      }
      Either::Right((Err(_), _)) => {
        tracing::warn!("TLS handshake timed out after {timeout:?}");
        return Ok(());
      }
    };
    // A HelloRetryRequest leaves ALPN unchosen when the session is first visible.
    tls.alpn = stream
      .negotiated_alpn()
      .map(|alpn| bytes::Bytes::copy_from_slice(&alpn));
    let wire = Wire::from_alpn(tls.alpn.as_deref());

    #[cfg(feature = "signals")]
    let label = peer.signal_label();
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_opened(label, true, None).await;
    }
    let io = Leased::new(HyperStream::new_tls(stream).compat(), lease);
    let result = serve_http(
      io,
      wire,
      peer,
      Some(tls),
      Arc::clone(&self.router),
      &self.settings,
    )
    .await;
    #[cfg(feature = "signals")]
    if let Some(label) = &label {
      signal_tx::emit_connection_closed(label, true, None).await;
    }
    result
  }
}

/// Runs the TLS handshake through rustls' lazy acceptor, the one compio-tls path that shows the
/// session, and reads its SNI and version as the Tokio path does.
#[cfg(feature = "tls")]
async fn handshake<S>(
  stream: S,
  config: &Arc<rustls::ServerConfig>,
) -> io::Result<(compio::tls::TlsStream<S>, TlsInfo)>
where
  S: Splittable + 'static,
  S::ReadHalf: AsyncRead + Unpin,
  S::WriteHalf: AsyncWrite + Unpin,
{
  let acceptor = rustls::server::Acceptor::default();
  let hello = compio::tls::LazyConfigAcceptor::new(acceptor, stream).await?;
  let mut tls = TlsInfo::default();
  let stream = hello
    .into_stream_with(Arc::clone(config), |session| {
      tls = crate::serve::tls_info(session);
    })
    .await?;
  Ok((stream, tls))
}
