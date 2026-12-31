//! What a listener speaks, and where it listens.

use std::io;
use std::net::SocketAddr;
use std::net::ToSocketAddrs;
#[cfg(unix)]
use std::path::PathBuf;

use tako_rs_core::router::AnyRouter;
#[cfg(local_router)]
use tako_rs_core::router::Local;
use tako_rs_core::router::Shared;

use super::Mode;
use super::backend::Runtime;
#[cfg(feature = "http3")]
use super::handler::QuicHandler;
use super::handler::TcpHandler;
#[cfg(feature = "udp")]
use super::handler::UdpHandler;
#[cfg(unix)]
use super::handler::UnixHandler;
#[cfg(feature = "tls")]
use crate::TlsCert;
use crate::serve::Protocol;

/// A `listen` call: what to speak, where, and the listener's own router if it has one.
#[doc(hidden)]
pub struct Entry<B: Runtime> {
  pub(crate) spec: Spec<B>,
  pub(crate) address: Address,
  pub(crate) router: Option<AnyRouter>,
}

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

/// A raw TCP handler, called with every accepted stream (Tokio's or compio's `TcpStream`, as the
/// server's runtime) and its peer address.
pub struct Tcp<F>(pub F);

/// A raw Unix-socket handler, called with every accepted stream (the runtime's `UnixStream`) and
/// its peer; listen on a [`Unix`] address.
#[cfg(unix)]
pub struct RawUnix<F>(pub F);

/// A raw UDP handler, called with every datagram, its sender, and the socket to reply on (the
/// runtime's `UdpSocket`).
#[cfg(feature = "udp")]
pub struct Udp<F>(pub F);

/// A raw QUIC handler, called with every accepted connection, on a UDP address. ALPN is `h3`
/// unless the cert is a [`TlsCert::rustls`] config, whose ALPN ids it keeps.
#[cfg(feature = "http3")]
pub struct Quic<F>(pub TlsCert, pub F);

/// A protocol a listener on worker model `M` can speak. A raw handler's future must be `Send` on
/// a multi-threaded server; thread-per-core, it need not be and stays on the accepting worker.
pub trait Listen<M: Mode>: sealed::IntoSpec<M> {}

/// A protocol whose requests go to a router: any but the raw ones, which have a handler instead.
#[diagnostic::on_unimplemented(
  message = "a listener of `{Self}` has no router",
  note = "a raw handler takes its connections itself; add it with `listen`"
)]
pub trait ListenHttp<M: Mode>: Listen<M> {}

/// A router mode that a server of worker model `M` runs.
#[diagnostic::on_unimplemented(
  message = "this server does not run a router of mode `{Self}`",
  note = "a local router needs a thread-per-core server"
)]
pub trait RunsOn<M: Mode>: tako_rs_core::router::Mode {}

impl<M: Mode> RunsOn<M> for Shared {}

#[cfg(local_router)]
impl<B: Runtime> RunsOn<super::ThreadPerCore<B>> for Local {}

mod raw;

pub(crate) mod sealed {
  pub trait IntoSpec<M: super::Mode> {
    #[doc(hidden)]
    fn into_spec(self) -> super::Spec<M::Runtime>;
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
  Tcp(TcpHandler<B>),
  #[cfg(feature = "udp")]
  Udp(UdpHandler<B>),
  #[cfg(unix)]
  RawUnix(UnixHandler<B>),
  #[cfg(feature = "http3")]
  Quic(TlsCert, QuicHandler),
}

macro_rules! listen_on_every_mode {
  ($ty:ty => $spec:expr) => {
    impl<M: Mode> sealed::IntoSpec<M> for $ty {
      fn into_spec(self) -> Spec<M::Runtime> {
        #[allow(
          clippy::redundant_closure_call,
          reason = "the macro takes the spec as a closure"
        )]
        ($spec)(self)
      }
    }
    impl<M: Mode> Listen<M> for $ty {}
    impl<M: Mode> ListenHttp<M> for $ty {}
  };
}

listen_on_every_mode!(Http1 => |_| Spec(Kind::Http(Protocol::Http1)));
#[cfg(feature = "http2")]
listen_on_every_mode!(H2c => |_| Spec(Kind::Http(Protocol::H2c)));
#[cfg(feature = "http2")]
listen_on_every_mode!(Http => |_| Spec(Kind::Http(Protocol::Http)));
#[cfg(not(feature = "http2"))]
listen_on_every_mode!(Http => |_| Spec(Kind::Http(Protocol::Http1)));
#[cfg(feature = "tls")]
listen_on_every_mode!(Tls => |tls: Tls| Spec(Kind::Tls(tls.0)));
#[cfg(feature = "http3")]
listen_on_every_mode!(H3 => |h3: H3| Spec(Kind::H3(h3.0)));
#[cfg(feature = "proxy-protocol")]
listen_on_every_mode!(Proxy<Http1> => |_| Spec(Kind::Http(Protocol::ProxyHttp1)));

/// Where a listener listens; built from anything [`IntoAddress`] takes.
pub struct Address(pub(crate) Where);

pub(crate) enum Where {
  Socket(io::Result<SocketAddr>),
  #[cfg(unix)]
  Unix(PathBuf),
  #[cfg(all(target_os = "linux", feature = "vsock"))]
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

/// A listener address: `"host:port"`, a [`SocketAddr`], [`Unix`], `Vsock`, or a bound
/// [`std::net::TcpListener`], Unix listener or [`std::net::UdpSocket`].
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
      let resolved = self.to_socket_addrs().and_then(|mut all| {
        let none = || io::Error::new(io::ErrorKind::InvalidInput, "it resolves to no address");
        all.next().ok_or_else(none)
      });
      resolved.map_err(|error| super::socket::cannot_listen(format_args!("`{self}`"), &error))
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

/// A Linux vsock address, for traffic between a VM and its host. Tokio serves it; a compio
/// server fails to start with one.
#[cfg(all(target_os = "linux", feature = "vsock"))]
#[derive(Debug, Clone, Copy)]
pub struct Vsock {
  pub cid: u32,
  pub port: u32,
}

#[cfg(all(target_os = "linux", feature = "vsock"))]
impl IntoAddress for Vsock {
  fn into_address(self) -> Address {
    Address(Where::Vsock {
      cid: self.cid,
      port: self.port,
    })
  }
}
