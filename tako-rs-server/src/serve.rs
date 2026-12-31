//! Serving one accepted connection, whichever runtime accepted it; the runtimes' accept loops
//! live in the submodules.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
#[cfg(any(feature = "proxy-protocol", feature = "tls"))]
use std::time::Duration;

use futures_util::future::Either;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::PeerAddr;
use tako_rs_core::conn_info::TlsInfo;
use tako_rs_core::conn_info::Transport;
#[cfg(unix)]
use tako_rs_core::conn_info::UnixPeerAddr;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::H1Options;
#[cfg(feature = "http2")]
use tako_rs_core::server_support::H2Options;
use tako_rs_core::server_support::Http;
use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::SendFile;
use tako_rs_core::server_support::ShutdownSignal;
use tako_rs_core::server_support::SocketCalls;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::UpgradeSupervisor;
#[cfg(unix)]
use tako_rs_core::server_support::annotate;
use tako_rs_core::server_support::connection_router;
use tako_rs_core::server_support::respond;
use tako_rs_core::server_support::serve_connection;
use tako_rs_core::types::Request;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use crate::ServerConfig;
use crate::config::Spoken;
#[cfg(feature = "proxy-protocol")]
use crate::proxy_protocol::Forwarding;
#[cfg(feature = "proxy-protocol")]
use crate::proxy_protocol::ProxyHeader;

mod connection;
pub(crate) mod mode;
#[cfg(feature = "compio")]
pub(crate) mod on_compio;
pub(crate) mod on_tokio;
#[cfg(feature = "http2")]
pub(crate) mod sniff;
mod stop;
#[cfg(feature = "tls")]
mod tls;

pub(crate) use connection::Connection;
pub(crate) use connection::HttpServing;

/// A socket whose drop can reset the connection, which tells the peer that a body was cut off.
pub(crate) trait ResetOnDrop {
  fn reset_on_drop(&self);
}

impl<S: ResetOnDrop, L> ResetOnDrop for Leased<S, L> {
  fn reset_on_drop(&self) {
    self.get_ref().reset_on_drop();
  }
}

#[cfg(feature = "tls")]
impl<S: ResetOnDrop> ResetOnDrop for tokio_rustls::server::TlsStream<S> {
  fn reset_on_drop(&self) {
    self.get_ref().0.reset_on_drop();
  }
}

/// The macOS kernel loses the reset to a peer whose window is full, and the peer waits forever.
const RESETS: bool = !cfg!(target_vendor = "apple");

fn close_with_reset(socket: socket2::SockRef<'_>) {
  // Fails only for a connection that is gone already.
  let _ = socket.set_linger(Some(std::time::Duration::ZERO));
}

/// Logs the error a raw handler returned. Clients leave all the time, so that is no `error!`.
fn report(from: impl std::fmt::Display, error: &io::Error) {
  use io::ErrorKind as Kind;
  let left = matches!(
    error.kind(),
    Kind::BrokenPipe
      | Kind::ConnectionAborted
      | Kind::ConnectionReset
      | Kind::NotConnected
      | Kind::TimedOut
      | Kind::UnexpectedEof
  );
  if left {
    tracing::debug!("connection from {from} ended early: {error}");
  } else {
    tracing::error!("raw handler failed for {from}: {error}");
  }
}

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
      Self::H2c => "HTTP/2",
      #[cfg(feature = "http2")]
      Self::Http => "HTTP/1.1 and HTTP/2",
      #[cfg(feature = "tls")]
      Self::Tls(config) if offers_http2(config) => "HTTP/1.1 and HTTP/2 over TLS",
      #[cfg(feature = "tls")]
      Self::Tls(_) => "HTTP/1.1 over TLS",
      #[cfg(feature = "proxy-protocol")]
      Self::ProxyHttp1 => "HTTP/1.1 behind the PROXY protocol",
    }
  }

  /// Adds what it speaks to `spoken`.
  pub(crate) fn tell(&self, spoken: &mut Spoken) {
    match self {
      Self::Http1 => spoken.http1 = true,
      #[cfg(feature = "http2")]
      Self::H2c => spoken.http2 = true,
      #[cfg(feature = "http2")]
      Self::Http => {
        spoken.http1 = true;
        spoken.http2 = true;
      }
      #[cfg(feature = "tls")]
      Self::Tls(config) => {
        spoken.tls = true;
        spoken.http1 = true;
        spoken.http2 |= offers_http2(config);
      }
      #[cfg(feature = "proxy-protocol")]
      Self::ProxyHttp1 => {
        spoken.proxy = true;
        spoken.http1 = true;
      }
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

#[cfg(feature = "tls")]
fn offers_http2(config: &rustls::ServerConfig) -> bool {
  config.alpn_protocols.iter().any(|id| id == b"h2")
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
    header: ProxyHeader,
    proxy: SocketAddr,
  },
  /// A transport without a socket address, such as vsock.
  #[cfg_attr(not(all(target_os = "linux", feature = "vsock")), allow(dead_code))]
  Other(String),
}

impl Peer {
  pub(crate) fn tcp(address: SocketAddr) -> Self {
    Self::Tcp(tako_rs_core::conn_info::canonical(address))
  }

  /// The client address lifecycle signals carry; only TCP peers emit them.
  #[cfg(feature = "signals")]
  pub(crate) fn signal_addr(&self) -> Option<SocketAddr> {
    match self {
      Self::Tcp(addr) => Some(*addr),
      #[cfg(feature = "proxy-protocol")]
      Self::Proxy { header, proxy } => Some(header.source.unwrap_or(*proxy)),
      _ => None,
    }
  }

  fn is_tcp(&self) -> bool {
    match self {
      Self::Tcp(_) => true,
      #[cfg(feature = "proxy-protocol")]
      Self::Proxy { .. } => true,
      _ => false,
    }
  }

  fn info(&self, wire: Wire, tls: Option<TlsInfo>) -> ConnInfo {
    let transport = match wire {
      Wire::Http1 => Transport::Http1,
      #[cfg(feature = "http2")]
      Wire::H2 => Transport::Http2,
    };
    let mut info = match self {
      Self::Tcp(addr) => ConnInfo::new(PeerAddr::Ip(*addr), transport),
      #[cfg(unix)]
      Self::Unix(peer) => ConnInfo::unix(peer.path.clone()),
      #[cfg(feature = "proxy-protocol")]
      Self::Proxy { header, proxy } => {
        return ConnInfo::tcp(header.source.unwrap_or(*proxy));
      }
      Self::Other(label) => ConnInfo::new(PeerAddr::Other(label.clone()), transport),
    };
    info.tls = tls;
    info
  }

  /// What the transport adds to each request beyond [`ConnInfo`], if anything.
  fn annotation(self) -> Option<Annotation> {
    match self {
      #[cfg(unix)]
      Self::Unix(peer) => Some(Annotation::Unix(peer)),
      #[cfg(feature = "proxy-protocol")]
      Self::Proxy { header, .. } => Some(Annotation::Proxy(Forwarding::new(header))),
      _ => None,
    }
  }
}

enum Annotation {
  #[cfg(unix)]
  Unix(UnixPeerAddr),
  #[cfg(feature = "proxy-protocol")]
  Proxy(Forwarding),
}

impl Annotation {
  #[cfg_attr(not(any(unix, feature = "proxy-protocol")), allow(unused_variables))]
  fn apply(&self, req: &mut Request) {
    match *self {
      #[cfg(unix)]
      Self::Unix(ref peer) => annotate(req.extensions_mut(), peer.clone()),
      #[cfg(feature = "proxy-protocol")]
      Self::Proxy(ref forwarding) => forwarding.apply(req),
    }
  }
}

/// A router under a count of its own, so the clones made through it do not contend on the
/// router's.
#[allow(
  clippy::redundant_allocation,
  reason = "the outer count is the handle's, the inner one the router's"
)]
pub(crate) type RouterHandle<M> = Arc<Arc<Router<M>>>;

/// The router handle a connection holds: the listener's own on a thread-per-core worker, where no
/// other thread touches its count, or one of the connection's own on a shared runtime.
pub(crate) fn connection_handle<M: Mode>(
  listener: &RouterHandle<M>,
  local: bool,
) -> RouterHandle<M> {
  if local {
    Arc::clone(listener)
  } else {
    connection_router(listener)
  }
}

/// What one HTTP listener serves: the router, its protocol, the `Alt-Svc` its TLS responses
/// carry, and the supervisor of its upgraded connections.
pub(crate) struct Service<M: Mode> {
  pub(crate) router: Arc<Router<M>>,
  pub(crate) protocol: Protocol,
  pub(crate) alt_svc: Option<http::HeaderValue>,
  pub(crate) upgrades: UpgradeSupervisor,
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
  /// The `Alt-Svc` that points TLS clients at HTTP/3, on every response that has none.
  pub(crate) alt_svc: Option<http::HeaderValue>,
}

impl Settings {
  /// Settings from `config`; upgraded connections register with `upgrades`.
  pub(crate) fn new(
    config: &ServerConfig,
    upgrades: UpgradeRegistry,
    alt_svc: Option<http::HeaderValue>,
  ) -> Self {
    let idle_timeout = config
      .header_read_timeout
      .filter(|timeout| !timeout.is_zero());
    let send_timeout = config.send_timeout.filter(|timeout| !timeout.is_zero());
    let upgrades = upgrades.worker_handle();
    Self {
      h1: H1Options {
        keep_alive: config.keep_alive,
        idle_timeout,
        half_close_timeout: config.half_close_timeout,
        send_timeout,
        upgrades: Some(upgrades.clone()),
        ..H1Options::default()
      },
      #[cfg(feature = "http2")]
      h2: {
        let mut h2 = H2Options {
          stream_buffer: config.h2_max_send_buf_size,
          keep_alive: config
            .h2_keep_alive_interval
            .filter(|interval| !interval.is_zero()),
          idle_timeout,
          send_timeout,
          max_stalled_bytes: config.h2_max_stalled_bytes,
          websockets: config.websockets(upgrades),
          ..H2Options::default()
        };
        h2.engine.max_concurrent_streams = config.h2_max_concurrent_streams;
        h2.engine.max_header_list_size = config.h2_max_header_list_size;
        h2
      },
      stopping: Arc::default(),
      #[cfg(feature = "proxy-protocol")]
      proxy_read_timeout: config.proxy_read_timeout,
      #[cfg(feature = "tls")]
      tls_handshake_timeout: config.tls_handshake_timeout,
      // Every response clones the value; a copy per worker keeps its count off a shared line.
      alt_svc: alt_svc.and_then(|value| http::HeaderValue::from_bytes(value.as_bytes()).ok()),
    }
  }
}

/// What [`ConnInfo`] reports about a TLS session, the same on every runtime.
#[cfg(feature = "tls")]
pub(crate) fn tls_info(session: &rustls::ServerConnection) -> TlsInfo {
  let mut info = TlsInfo::default();
  info.alpn = session.alpn_protocol().map(bytes::Bytes::copy_from_slice);
  info.sni = session.server_name().map(Arc::<str>::from);
  info.version = session.protocol_version().map(tls_version);
  info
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

/// Reads a connection's first bytes within the header read deadline to pick HTTP/1.1 or h2c;
/// `None` when the client sent nothing in time or the read failed.
#[cfg(feature = "http2")]
pub(crate) async fn sniff_http<S>(
  io: &mut S,
  settings: &Settings,
  stop: &tokio_util::sync::CancellationToken,
) -> Option<(Wire, bytes::Bytes)>
where
  S: AsyncRead + Unpin,
{
  let sniffed = async {
    match settings.h1.idle_timeout {
      Some(deadline) => tako_rs_core::rt::timeout(deadline, sniff::sniff(io))
        .await
        .ok()?,
      None => sniff::sniff(io).await,
    }
    .ok()
  };
  tokio::select! {
    biased;
    sniffed = sniffed => sniffed,
    // An HTTP/1.1 connection without a request closes by now, without an answer.
    () = stop.cancelled() => Some((Wire::Http1, bytes::Bytes::new())),
  }
}

/// Serves HTTP on an accepted, handshaken connection; a plain function, so the connection's task
/// does not keep its arguments next to the future they moved into.
pub(crate) fn serve_http<S, M: Mode>(
  io: S,
  send_file: Option<SendFile<S>>,
  wire: Wire,
  peer: Peer,
  tls: Option<TlsInfo>,
  router: RouterHandle<M>,
  settings: &Settings,
) -> impl Future<Output = io::Result<()>> + use<S, M>
where
  S: AsyncRead + AsyncWrite + ResetOnDrop + Unpin + Send + 'static,
{
  let calls = SocketCalls {
    send_file,
    reset_on_drop: RESETS.then_some(S::reset_on_drop as fn(&S)),
  };
  let plain_tcp = tls.is_none() && peer.is_tcp();
  let info = peer.info(wire, tls);
  let stopping = Arc::clone(&settings.stopping);
  let http = match wire {
    Wire::Http1 => Http::Http1(H1Options {
      plain_tcp,
      ..settings.h1.clone()
    }),
    #[cfg(feature = "http2")]
    Wire::H2 => Http::Http2(settings.h2.clone()),
  };
  let annotation = peer.annotation();
  let answer = move |mut req: Request| {
    if let Some(annotation) = &annotation {
      annotation.apply(&mut req);
    }
    respond(&router, req, &info)
  };
  let Some(alt_svc) = settings.alt_svc.clone() else {
    return Either::Left(serve_connection(io, calls, http, stopping, answer));
  };
  let start = move |req| {
    let pending = answer(req);
    let alt_svc = alt_svc.clone();
    async move {
      let mut response = pending.await;
      response
        .headers_mut()
        .entry(http::header::ALT_SVC)
        .or_insert(alt_svc);
      response
    }
  };
  Either::Right(serve_connection(io, calls, http, stopping, start))
}
