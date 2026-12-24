//! Serving one accepted connection, whichever runtime accepted it; the runtimes' accept loops
//! live in the submodules.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::PeerAddr;
use tako_rs_core::conn_info::TlsInfo;
use tako_rs_core::conn_info::Transport;
#[cfg(unix)]
use tako_rs_core::conn_info::UnixPeerAddr;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::H1Options;
#[cfg(feature = "http2")]
use tako_rs_core::server_support::H2Options;
use tako_rs_core::server_support::ShutdownSignal;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::connection_router;
use tako_rs_core::server_support::respond;
use tako_rs_core::server_support::serve_h1_fn;
use tako_rs_core::server_support::serve_h1_with;
#[cfg(feature = "http2")]
use tako_rs_core::server_support::serve_h2_fn;
#[cfg(feature = "http2")]
use tako_rs_core::server_support::serve_h2_with;
use tako_rs_core::types::Request;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use crate::ServerConfig;
use crate::h1_settings::h1_options;
#[cfg(feature = "http2")]
use crate::h2_settings::h2_options;
#[cfg(feature = "proxy-protocol")]
use crate::proxy_protocol::ProxyHeader;

#[cfg(feature = "compio")]
pub(crate) mod on_compio;
#[cfg(not(feature = "compio"))]
pub(crate) mod on_tokio;
#[cfg(feature = "http2")]
pub(crate) mod sniff;

/// What a listener speaks on every connection it accepts.
#[derive(Clone)]
pub(crate) enum Protocol {
  Http1,
  #[cfg(feature = "http2")]
  H2c,
  /// HTTP/2 when a connection opens with its preface, HTTP/1.1 otherwise.
  #[cfg(feature = "http2")]
  Http,
  /// HTTP/2 when ALPN picks `h2`, HTTP/1.1 otherwise.
  #[cfg(feature = "tls")]
  Tls(Arc<rustls::ServerConfig>),
  /// HTTP/1.1 after a PROXY protocol v1 or v2 header names the real client.
  #[cfg(feature = "proxy-protocol")]
  ProxyHttp1,
}

impl Protocol {
  pub(crate) fn name(&self) -> &'static str {
    match self {
      Self::Http1 => "HTTP/1.1",
      #[cfg(feature = "http2")]
      Self::H2c => "h2c",
      #[cfg(feature = "http2")]
      Self::Http => "HTTP/1.1 and h2c",
      #[cfg(feature = "tls")]
      Self::Tls(_) => "TLS",
      #[cfg(feature = "proxy-protocol")]
      Self::ProxyHttp1 => "PROXY protocol HTTP/1.1",
    }
  }

  pub(crate) fn is_tls(&self) -> bool {
    #[cfg(feature = "tls")]
    let tls = matches!(self, Self::Tls(_));
    #[cfg(not(feature = "tls"))]
    let tls = {
      let _ = self;
      false
    };
    tls
  }
}

/// The HTTP version spoken once any TLS or PROXY preamble is done.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
  Http1,
  #[cfg(feature = "http2")]
  H2,
}

impl Wire {
  /// The version ALPN chose; anything but `h2` is HTTP/1.1.
  #[cfg_attr(not(feature = "tls"), allow(dead_code))]
  pub(crate) fn from_alpn(alpn: Option<&[u8]>) -> Self {
    #[cfg(feature = "http2")]
    if alpn == Some(b"h2") {
      return Self::H2;
    }
    let _ = alpn;
    Self::Http1
  }
}

/// Remote end of an accepted connection.
pub(crate) enum Peer {
  Tcp(SocketAddr),
  #[cfg(unix)]
  Unix(UnixPeerAddr),
  /// The client a PROXY protocol header named, in front of the proxy's own address.
  #[cfg(feature = "proxy-protocol")]
  Proxy {
    header: Box<ProxyHeader>,
    proxy: SocketAddr,
  },
  /// A transport without a socket address, such as vsock.
  #[cfg_attr(
    not(all(target_os = "linux", feature = "vsock", not(feature = "compio"))),
    allow(dead_code)
  )]
  Other(String),
}

impl Peer {
  /// The label lifecycle signals carry; only TCP peers emit them.
  #[cfg(feature = "signals")]
  pub(crate) fn signal_label(&self) -> Option<String> {
    match self {
      Self::Tcp(addr) => Some(addr.to_string()),
      _ => None,
    }
  }

  fn info(&self, wire: Wire, tls: Option<TlsInfo>) -> ConnInfo {
    let transport = match wire {
      Wire::Http1 => Transport::Http1,
      #[cfg(feature = "http2")]
      Wire::H2 => Transport::Http2,
    };
    match self {
      Self::Tcp(addr) => ConnInfo {
        peer: PeerAddr::Ip(*addr),
        transport,
        tls,
      },
      #[cfg(unix)]
      Self::Unix(peer) => ConnInfo::unix(peer.path.clone()),
      #[cfg(feature = "proxy-protocol")]
      Self::Proxy { header, proxy } => ConnInfo::tcp(header.source.unwrap_or(*proxy)),
      Self::Other(label) => ConnInfo {
        peer: PeerAddr::Other(label.clone()),
        transport,
        tls,
      },
    }
  }

  /// What the transport adds to each request beyond [`ConnInfo`], if anything.
  fn annotation(self) -> Option<Annotation> {
    match self {
      #[cfg(unix)]
      Self::Unix(peer) => Some(Annotation::Unix(peer)),
      #[cfg(feature = "proxy-protocol")]
      Self::Proxy { header, .. } => Some(Annotation::Proxy(header)),
      _ => None,
    }
  }
}

enum Annotation {
  #[cfg(unix)]
  Unix(UnixPeerAddr),
  #[cfg(feature = "proxy-protocol")]
  Proxy(Box<ProxyHeader>),
}

impl Annotation {
  fn apply(&self, req: &mut Request) {
    match *self {
      #[cfg(unix)]
      Self::Unix(ref peer) => {
        req.extensions_mut().insert(peer.clone());
      }
      #[cfg(feature = "proxy-protocol")]
      Self::Proxy(ref header) => crate::proxy_protocol::apply_to_request(req, header),
    }
  }
}

/// What one listener serves: the router, its protocol, and the `Alt-Svc` its TLS responses carry.
pub(crate) struct Service {
  pub(crate) router: Arc<Router>,
  pub(crate) protocol: Protocol,
  pub(crate) alt_svc: Option<http::HeaderValue>,
}

/// Per-connection settings, copied out of [`ServerConfig`] once per listener.
#[derive(Clone)]
pub(crate) struct Settings {
  pub(crate) h1: H1Options,
  #[cfg(feature = "http2")]
  pub(crate) h2: H2Options,
  /// Starts the graceful close of every connection served with these settings.
  pub(crate) stopping: Arc<ShutdownSignal>,
  #[cfg(feature = "proxy-protocol")]
  pub(crate) proxy_read_timeout: Duration,
  #[cfg(feature = "tls")]
  pub(crate) tls_handshake_timeout: Duration,
  /// Added to every response, such as the `Alt-Svc` that points TLS clients at HTTP/3.
  pub(crate) alt_svc: Option<http::HeaderValue>,
}

impl Settings {
  pub(crate) fn new(config: &ServerConfig, upgrades: UpgradeRegistry) -> Self {
    Self {
      h1: h1_options(config, Some(upgrades)),
      #[cfg(feature = "http2")]
      h2: h2_options(config),
      stopping: Arc::default(),
      #[cfg(feature = "proxy-protocol")]
      proxy_read_timeout: config.proxy_read_timeout,
      #[cfg(feature = "tls")]
      tls_handshake_timeout: config.tls_handshake_timeout,
      alt_svc: None,
    }
  }
}

/// Reads a connection's first bytes within the header read deadline to pick HTTP/1.1 or h2c;
/// `None` when the client sent nothing in time or the read failed.
#[cfg(feature = "http2")]
pub(crate) async fn sniff_http<S>(io: &mut S, settings: &Settings) -> Option<(Wire, bytes::Bytes)>
where
  S: AsyncRead + Unpin,
{
  let sniffed = match settings.h1.idle_timeout {
    Some(deadline) => tako_rs_core::rt::timeout(deadline, sniff::sniff(io))
      .await
      .ok()?,
    None => sniff::sniff(io).await,
  };
  sniffed.ok()
}

/// Serves HTTP on an accepted, handshaken connection; `sleep` is the runtime's timer.
pub(crate) async fn serve_http<S, T, Z>(
  io: S,
  wire: Wire,
  peer: Peer,
  tls: Option<TlsInfo>,
  router: &Arc<Router>,
  settings: &Settings,
  sleep: T,
) -> io::Result<()>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  T: Fn(Duration) -> Z + Unpin,
  Z: Future<Output = ()>,
{
  let info = peer.info(wire, tls);
  let stopping = Arc::clone(&settings.stopping);
  let annotation = peer.annotation();
  if annotation.is_none() && settings.alt_svc.is_none() {
    #[cfg(feature = "http2")]
    if wire == Wire::H2 {
      return serve_h2_with(io, router, info, settings.h2, stopping, sleep).await;
    }
    return serve_h1_with(io, router, info, settings.h1.clone(), stopping, sleep).await;
  }

  let router = connection_router(router);
  let alt_svc = settings.alt_svc.clone();
  let start = move |mut req: Request| {
    if let Some(annotation) = &annotation {
      annotation.apply(&mut req);
    }
    let pending = respond(Arc::clone(&router), req, &info);
    let alt_svc = alt_svc.clone();
    async move {
      let mut response = pending.await;
      if let Some(alt_svc) = alt_svc {
        response
          .headers_mut()
          .insert(http::header::ALT_SVC, alt_svc);
      }
      response
    }
  };
  #[cfg(feature = "http2")]
  if wire == Wire::H2 {
    return serve_h2_fn(io, settings.h2, stopping, sleep, start).await;
  }
  serve_h1_fn(io, settings.h1.clone(), stopping, sleep, start).await
}
