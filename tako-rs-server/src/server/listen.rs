//! What a listener speaks, and where it listens.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::net::ToSocketAddrs;
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

#[cfg(feature = "compio")]
use super::backend::Compio;
use super::backend::Runtime;
#[cfg(not(feature = "compio"))]
use super::backend::Tokio;
#[cfg(any(feature = "tls", feature = "http3"))]
use crate::TlsCert;
use crate::serve::Protocol;

/// HTTP/1.1, with WebSocket and other upgrades.
#[derive(Debug, Clone, Copy)]
pub struct Http1;

/// HTTP/2 with prior knowledge over cleartext TCP.
#[cfg(feature = "http2")]
#[derive(Debug, Clone, Copy)]
pub struct H2c;

/// Cleartext HTTP/1.1 and HTTP/2 on one port: a connection opening with the HTTP/2 preface gets
/// HTTP/2, any other HTTP/1.1. Without the `http2` feature it is [`Http1`].
#[derive(Debug, Clone, Copy)]
pub struct Http;

/// TLS: ALPN `h2` gets HTTP/2 with the `http2` feature, anything else HTTP/1.1.
#[cfg(feature = "tls")]
#[derive(Clone)]
pub struct Tls(pub TlsCert);

/// HTTP/3 over QUIC, on a UDP address.
#[cfg(feature = "http3")]
#[derive(Clone)]
pub struct H3(pub TlsCert);

/// HTTP/1.1 behind a PROXY protocol v1 or v2 header, which names the real client.
#[cfg(feature = "proxy-protocol")]
#[derive(Debug, Clone, Copy)]
pub struct Proxy<P>(pub P);

/// A raw TCP handler, called with every accepted stream and its peer address.
pub struct Tcp<F>(pub F);

/// A raw Unix-socket handler, called with every accepted stream and its peer; listen on a
/// [`Unix`] address.
#[cfg(unix)]
pub struct RawUnix<F>(pub F);

/// A raw UDP handler, called with every datagram, its sender, and the socket to reply on.
#[cfg(feature = "udp")]
pub struct Udp<F>(pub F);

/// A raw QUIC handler, called with every accepted connection, on a UDP address. ALPN is `h3`
/// unless the cert is a [`TlsCert::rustls`] config, whose ALPN ids it keeps.
#[cfg(feature = "http3")]
pub struct Quic<F>(pub TlsCert, pub F);

/// A protocol a listener on runtime `B` can speak.
pub trait Listen<B: Runtime>: sealed::IntoSpec<B> {}

pub(crate) mod sealed {
  pub trait IntoSpec<B: super::Runtime> {
    #[doc(hidden)]
    fn into_spec(self) -> super::Spec<B>;
  }
}

/// A listener's protocol, with what it needs to start.
#[doc(hidden)]
pub struct Spec<B: Runtime>(pub(crate) Kind<B>);

pub(crate) enum Kind<B: Runtime> {
  Http(Protocol),
  #[cfg(feature = "tls")]
  Tls(TlsCert),
  #[cfg(feature = "http3")]
  H3(TlsCert),
  Tcp(B::TcpHandler),
  #[cfg(feature = "udp")]
  Udp(B::UdpHandler),
  #[cfg(unix)]
  RawUnix(B::UnixHandler),
  #[cfg(feature = "http3")]
  Quic(TlsCert, B::QuicHandler),
}

impl<B: Runtime> Kind<B> {
  /// Whether this listener binds UDP rather than a stream socket.
  pub(crate) fn is_datagram(&self) -> bool {
    match self {
      #[cfg(feature = "http3")]
      Self::H3(_) | Self::Quic(..) => true,
      #[cfg(feature = "udp")]
      Self::Udp(_) => true,
      _ => false,
    }
  }
}

macro_rules! listen_for_every_runtime {
  ($ty:ty => $spec:expr) => {
    impl<B: Runtime> sealed::IntoSpec<B> for $ty {
      fn into_spec(self) -> Spec<B> {
        #[allow(
          clippy::redundant_closure_call,
          reason = "the macro takes the spec as a closure"
        )]
        ($spec)(self)
      }
    }
    impl<B: Runtime> Listen<B> for $ty {}
  };
}

listen_for_every_runtime!(Http1 => |_| Spec(Kind::Http(Protocol::Http1)));
#[cfg(feature = "http2")]
listen_for_every_runtime!(H2c => |_| Spec(Kind::Http(Protocol::H2c)));
#[cfg(feature = "http2")]
listen_for_every_runtime!(Http => |_| Spec(Kind::Http(Protocol::Http)));
#[cfg(not(feature = "http2"))]
listen_for_every_runtime!(Http => |_| Spec(Kind::Http(Protocol::Http1)));
#[cfg(feature = "tls")]
listen_for_every_runtime!(Tls => |tls: Tls| Spec(Kind::Tls(tls.0)));
#[cfg(feature = "http3")]
listen_for_every_runtime!(H3 => |h3: H3| Spec(Kind::H3(h3.0)));
#[cfg(feature = "proxy-protocol")]
listen_for_every_runtime!(Proxy<Http1> => |_| Spec(Kind::Http(Protocol::ProxyHttp1)));

#[cfg(not(feature = "compio"))]
impl<F, Fut> sealed::IntoSpec<Tokio> for Tcp<F>
where
  F: Fn(tokio::net::TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = io::Result<()>> + Send + 'static,
{
  fn into_spec(self) -> Spec<Tokio> {
    let handler = self.0;
    let handler: super::backend::TokioTcpHandler = Arc::new(move |stream, peer| {
      let served: Pin<Box<dyn Future<Output = io::Result<()>> + Send>> =
        Box::pin(handler(stream, peer));
      served
    });
    Spec(Kind::Tcp(handler))
  }
}

#[cfg(not(feature = "compio"))]
impl<F, Fut> Listen<Tokio> for Tcp<F>
where
  F: Fn(tokio::net::TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = io::Result<()>> + Send + 'static,
{
}

#[cfg(feature = "compio")]
impl<F, Fut> sealed::IntoSpec<Compio> for Tcp<F>
where
  F: Fn(compio::net::TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = io::Result<()>> + 'static,
{
  fn into_spec(self) -> Spec<Compio> {
    let handler = self.0;
    let handler: super::backend::CompioTcpHandler = Arc::new(move |stream, peer| {
      let served: Pin<Box<dyn Future<Output = io::Result<()>>>> = Box::pin(handler(stream, peer));
      served
    });
    Spec(Kind::Tcp(handler))
  }
}

#[cfg(feature = "compio")]
impl<F, Fut> Listen<Compio> for Tcp<F>
where
  F: Fn(compio::net::TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = io::Result<()>> + 'static,
{
}

#[cfg(all(feature = "udp", not(feature = "compio")))]
impl<F, Fut> sealed::IntoSpec<Tokio> for Udp<F>
where
  F: Fn(Vec<u8>, SocketAddr, Arc<tokio::net::UdpSocket>) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  fn into_spec(self) -> Spec<Tokio> {
    let handler = self.0;
    let handler: super::backend::TokioUdpHandler = Arc::new(move |data, peer, socket| {
      let served: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(handler(data, peer, socket));
      served
    });
    Spec(Kind::Udp(handler))
  }
}

#[cfg(all(feature = "udp", not(feature = "compio")))]
impl<F, Fut> Listen<Tokio> for Udp<F>
where
  F: Fn(Vec<u8>, SocketAddr, Arc<tokio::net::UdpSocket>) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
}

#[cfg(all(feature = "udp", feature = "compio"))]
impl<F, Fut> sealed::IntoSpec<Compio> for Udp<F>
where
  F: Fn(Vec<u8>, SocketAddr, Arc<compio::net::UdpSocket>) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + 'static,
{
  fn into_spec(self) -> Spec<Compio> {
    let handler = self.0;
    let handler: super::backend::CompioUdpHandler = Arc::new(move |data, peer, socket| {
      let served: Pin<Box<dyn Future<Output = ()>>> = Box::pin(handler(data, peer, socket));
      served
    });
    Spec(Kind::Udp(handler))
  }
}

#[cfg(all(feature = "udp", feature = "compio"))]
impl<F, Fut> Listen<Compio> for Udp<F>
where
  F: Fn(Vec<u8>, SocketAddr, Arc<compio::net::UdpSocket>) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + 'static,
{
}

#[cfg(all(unix, not(feature = "compio")))]
impl<F, Fut> sealed::IntoSpec<Tokio> for RawUnix<F>
where
  F: Fn(tokio::net::UnixStream, tako_rs_core::conn_info::UnixPeerAddr) -> Fut
    + Send
    + Sync
    + 'static,
  Fut: Future<Output = io::Result<()>> + Send + 'static,
{
  fn into_spec(self) -> Spec<Tokio> {
    let handler = self.0;
    let handler: super::backend::TokioUnixHandler = Arc::new(move |stream, peer| {
      let served: Pin<Box<dyn Future<Output = io::Result<()>> + Send>> =
        Box::pin(handler(stream, peer));
      served
    });
    Spec(Kind::RawUnix(handler))
  }
}

#[cfg(all(unix, not(feature = "compio")))]
impl<F, Fut> Listen<Tokio> for RawUnix<F>
where
  F: Fn(tokio::net::UnixStream, tako_rs_core::conn_info::UnixPeerAddr) -> Fut
    + Send
    + Sync
    + 'static,
  Fut: Future<Output = io::Result<()>> + Send + 'static,
{
}

#[cfg(all(unix, feature = "compio"))]
impl<F, Fut> sealed::IntoSpec<Compio> for RawUnix<F>
where
  F: Fn(compio::net::UnixStream, tako_rs_core::conn_info::UnixPeerAddr) -> Fut
    + Send
    + Sync
    + 'static,
  Fut: Future<Output = io::Result<()>> + 'static,
{
  fn into_spec(self) -> Spec<Compio> {
    let handler = self.0;
    let handler: super::backend::CompioUnixHandler = Arc::new(move |stream, peer| {
      let served: Pin<Box<dyn Future<Output = io::Result<()>>>> = Box::pin(handler(stream, peer));
      served
    });
    Spec(Kind::RawUnix(handler))
  }
}

#[cfg(all(unix, feature = "compio"))]
impl<F, Fut> Listen<Compio> for RawUnix<F>
where
  F: Fn(compio::net::UnixStream, tako_rs_core::conn_info::UnixPeerAddr) -> Fut
    + Send
    + Sync
    + 'static,
  Fut: Future<Output = io::Result<()>> + 'static,
{
}

#[cfg(all(feature = "http3", not(feature = "compio")))]
impl<F, Fut> sealed::IntoSpec<Tokio> for Quic<F>
where
  F: Fn(crate::RawQuicSession) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  fn into_spec(self) -> Spec<Tokio> {
    let Self(cert, handler) = self;
    let handler = crate::quic::QuicHandler::Shared(Arc::new(move |session| {
      Box::pin(handler(session)) as crate::quic::SendTask
    }));
    Spec(Kind::Quic(cert, handler))
  }
}

#[cfg(all(feature = "http3", not(feature = "compio")))]
impl<F, Fut> Listen<Tokio> for Quic<F>
where
  F: Fn(crate::RawQuicSession) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
}

#[cfg(all(feature = "http3", feature = "compio"))]
impl<F, Fut> sealed::IntoSpec<Compio> for Quic<F>
where
  F: Fn(crate::RawQuicSession) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + 'static,
{
  fn into_spec(self) -> Spec<Compio> {
    let Self(cert, handler) = self;
    let handler = crate::quic::QuicHandler::Local(Arc::new(move |session| {
      Box::pin(handler(session)) as crate::quic::LocalTask
    }));
    Spec(Kind::Quic(cert, handler))
  }
}

#[cfg(all(feature = "http3", feature = "compio"))]
impl<F, Fut> Listen<Compio> for Quic<F>
where
  F: Fn(crate::RawQuicSession) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + 'static,
{
}

/// Where a listener listens; built from anything [`IntoAddress`] takes.
pub struct Address(pub(crate) Where);

pub(crate) enum Where {
  Socket(io::Result<SocketAddr>),
  #[cfg(unix)]
  Unix(PathBuf),
  #[cfg(all(target_os = "linux", feature = "vsock", not(feature = "compio")))]
  Vsock {
    cid: u32,
    port: u32,
  },
  /// A socket bound elsewhere, such as one inherited through socket activation.
  Listener(std::net::TcpListener),
  /// A Unix socket bound elsewhere; its file is left in place after shutdown.
  #[cfg(unix)]
  UnixListener(std::os::unix::net::UnixListener),
  /// A UDP socket bound elsewhere; its kernel buffers are left as they are.
  #[cfg(any(feature = "http3", feature = "udp"))]
  UdpSocket(std::net::UdpSocket),
}

/// A listener address: `"host:port"`, a [`SocketAddr`], [`Unix`], [`Vsock`] on Tokio, or a bound
/// [`std::net::TcpListener`], Unix listener or [`std::net::UdpSocket`].
#[cfg_attr(
  all(target_os = "linux", feature = "vsock", feature = "compio"),
  diagnostic::on_unimplemented(
    message = "`{Self}` is not a listener address on compio",
    note = "compio has no vsock sockets; `Vsock` listens on `Backend::Tokio` only"
  )
)]
pub trait IntoAddress {
  fn into_address(self) -> Address;
}

impl IntoAddress for Address {
  fn into_address(self) -> Address {
    self
  }
}

impl IntoAddress for &str {
  fn into_address(self) -> Address {
    let resolved = self.parse::<SocketAddr>().or_else(|_| {
      self.to_socket_addrs()?.next().ok_or_else(|| {
        io::Error::new(
          io::ErrorKind::InvalidInput,
          format!("`{self}` resolves to no address"),
        )
      })
    });
    Address(Where::Socket(resolved))
  }
}

impl IntoAddress for String {
  fn into_address(self) -> Address {
    self.as_str().into_address()
  }
}

impl IntoAddress for SocketAddr {
  fn into_address(self) -> Address {
    Address(Where::Socket(Ok(self)))
  }
}

impl IntoAddress for (std::net::IpAddr, u16) {
  fn into_address(self) -> Address {
    SocketAddr::from(self).into_address()
  }
}

impl IntoAddress for ([u8; 4], u16) {
  fn into_address(self) -> Address {
    SocketAddr::from(self).into_address()
  }
}

impl IntoAddress for std::net::TcpListener {
  fn into_address(self) -> Address {
    Address(Where::Listener(self))
  }
}

#[cfg(unix)]
impl IntoAddress for std::os::unix::net::UnixListener {
  fn into_address(self) -> Address {
    Address(Where::UnixListener(self))
  }
}

#[cfg(any(feature = "http3", feature = "udp"))]
impl IntoAddress for std::net::UdpSocket {
  fn into_address(self) -> Address {
    Address(Where::UdpSocket(self))
  }
}

/// A Unix domain socket path; a path starting with `@` names a Linux abstract socket.
#[cfg(unix)]
#[derive(Debug, Clone)]
pub struct Unix<P>(pub P);

#[cfg(unix)]
impl<P: Into<PathBuf>> IntoAddress for Unix<P> {
  fn into_address(self) -> Address {
    Address(Where::Unix(self.0.into()))
  }
}

/// A Linux vsock address, for traffic between a VM and its host; Tokio only.
#[cfg(all(target_os = "linux", feature = "vsock"))]
#[derive(Debug, Clone, Copy)]
pub struct Vsock {
  pub cid: u32,
  pub port: u32,
}

#[cfg(all(target_os = "linux", feature = "vsock", not(feature = "compio")))]
impl IntoAddress for Vsock {
  fn into_address(self) -> Address {
    Address(Where::Vsock {
      cid: self.cid,
      port: self.port,
    })
  }
}
