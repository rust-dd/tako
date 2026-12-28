//! Binds listener sockets before any worker starts, so `start` reports bind errors.

use std::io;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::net::TcpStream;
use std::time::Duration;

use socket2::Domain;
use socket2::Protocol;
use socket2::Socket;
use socket2::Type;

/// How long [`is_served`] waits for an answer, which comes at once on the same machine.
const PROBE: Duration = Duration::from_millis(100);

/// Warns once on macOS and the BSDs, where `SO_REUSEPORT` sends every connection to the last
/// binder. Linux balances, and on Windows the workers accept from one shared socket.
pub(crate) fn warn_reuseport_platform_once() {
  static WARNED: std::sync::Once = std::sync::Once::new();
  WARNED.call_once(|| {
    #[cfg(all(unix, not(target_os = "linux")))]
    {
      tracing::warn!(
        "tako: SO_REUSEPORT is being used on a non-Linux Unix \
         platform with `balance_connections` disabled. The kernel typically \
         sends incoming connections only to the most recent binder, so \
         multi-worker thread-per-core mode will not load-balance. Enable \
         `balance_connections`, use a single worker, or run on Linux."
      );
    }
  });
}

/// Names the address, which the system's own errors leave out.
pub(crate) fn cannot_listen(at: impl std::fmt::Display, error: &io::Error) -> io::Error {
  io::Error::new(error.kind(), format!("cannot listen on {at}: {error}"))
}

/// Whether a server answers at `addr`. `SO_REUSEPORT` lets a second one listen there without an
/// error, and whoever started it twice by mistake then reaches either of them.
pub(crate) fn is_served(addr: SocketAddr) -> bool {
  let ip = match addr.ip() {
    IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
    IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
    ip => ip,
  };
  let probe = TcpStream::connect_timeout(&SocketAddr::new(ip, addr.port()), PROBE);
  // A probe that got the port itself as its own is connected to itself.
  probe.is_ok_and(|probe| probe.local_addr().ok() != probe.peer_addr().ok())
}

/// A listening TCP socket; with `reuse_port`, other workers can bind the same address.
pub(crate) fn bind_tcp(
  addr: SocketAddr,
  backlog: i32,
  reuse_port: bool,
) -> io::Result<std::net::TcpListener> {
  let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
  // Windows has no `SO_REUSEPORT`, and its `SO_REUSEADDR` lets two servers take one port.
  #[cfg(unix)]
  {
    socket.set_reuse_address(true)?;
    if reuse_port {
      socket.set_reuse_port(true)?;
    }
  }
  #[cfg(not(unix))]
  let _ = reuse_port;
  socket.set_nonblocking(true)?;
  socket.bind(&addr.into())?;
  socket.listen(backlog)?;
  Ok(socket.into())
}

/// A listening vsock socket.
#[cfg(all(target_os = "linux", feature = "vsock"))]
pub(crate) fn bind_vsock(cid: u32, port: u32, backlog: i32) -> io::Result<std::os::fd::OwnedFd> {
  let socket = Socket::new(Domain::VSOCK, Type::STREAM, None)?;
  socket.set_nonblocking(true)?;
  socket.bind(&socket2::SockAddr::vsock(cid, port))?;
  socket.listen(backlog)?;
  Ok(socket.into())
}

/// Turns Nagle's algorithm off on a listener. Unix sockets accepted from it inherit the option, so
/// a connection needs no call of its own; elsewhere each still sets it.
pub(crate) fn without_nagle(listener: std::net::TcpListener) -> std::net::TcpListener {
  let _ = socket2::SockRef::from(&listener).set_tcp_nodelay(true);
  listener
}

/// Unsent bytes past which an HTTP connection's socket takes no more. Without it, a client that
/// stops reading leaves megabytes of responses in the kernel, counted against the server's memory.
#[cfg(target_os = "linux")]
const NOTSENT_LOWAT: u32 = 16 << 10;

/// [`without_nagle`] for HTTP listeners, whose accepted sockets on Linux also inherit
/// `NOTSENT_LOWAT`.
pub(crate) fn for_http(listener: std::net::TcpListener) -> std::net::TcpListener {
  #[cfg(target_os = "linux")]
  let _ = socket2::SockRef::from(&listener).set_tcp_notsent_lowat(NOTSENT_LOWAT);
  without_nagle(listener)
}

/// One socket per worker on one port: the first resolves port 0 and the rest bind its port.
pub(crate) fn bind_tcp_group(
  addr: SocketAddr,
  backlog: i32,
  workers: usize,
) -> io::Result<Vec<std::net::TcpListener>> {
  let first = bind_tcp(addr, backlog, workers > 1)?;
  let shared = first.local_addr()?;
  let mut sockets = Vec::with_capacity(workers);
  for _ in 1..workers {
    // Without `SO_REUSEPORT` every worker accepts from one shared socket.
    let socket = if cfg!(unix) {
      bind_tcp(shared, backlog, true)?
    } else {
      first.try_clone()?
    };
    sockets.push(socket);
  }
  sockets.insert(0, first);
  Ok(sockets)
}

/// A bound UDP socket with `buffer`-byte kernel buffers, if given; with `reuse_port`, other
/// workers can bind the same address.
#[cfg(any(feature = "http3", feature = "udp"))]
fn bind_udp(
  addr: SocketAddr,
  reuse_port: bool,
  buffer: Option<usize>,
) -> io::Result<std::net::UdpSocket> {
  let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
  // For port 0, Linux may pick a port that another socket with the option already has.
  #[cfg(unix)]
  if reuse_port && addr.port() != 0 {
    socket.set_reuse_port(true)?;
  }
  #[cfg(not(unix))]
  let _ = reuse_port;
  if let Some(size) = buffer {
    // A kernel that refuses the size keeps its own, which `check_buffers` reports.
    let _ = socket.set_recv_buffer_size(size);
    let _ = socket.set_send_buffer_size(size);
  }
  socket.set_nonblocking(true)?;
  socket.bind(&addr.into())?;
  #[cfg(unix)]
  if reuse_port && addr.port() == 0 {
    socket.set_reuse_port(true)?;
  }
  Ok(socket.into())
}

/// [`bind_tcp_group`] for UDP.
#[cfg(any(feature = "http3", feature = "udp"))]
pub(crate) fn bind_udp_group(
  addr: SocketAddr,
  workers: usize,
  buffer: Option<usize>,
) -> io::Result<Vec<std::net::UdpSocket>> {
  let first = bind_udp(addr, workers > 1, buffer)?;
  let shared = first.local_addr()?;
  if let Some(size) = buffer {
    check_buffers(&first, size);
  }
  let mut sockets = vec![first];
  for _ in 1..workers {
    sockets.push(bind_udp(shared, true, buffer)?);
  }
  Ok(sockets)
}

/// Warns when the kernel gave `socket` smaller buffers than `size`, which drops datagrams under
/// load.
#[cfg(any(feature = "http3", feature = "udp"))]
fn check_buffers(socket: &std::net::UdpSocket, size: usize) {
  let socket = socket2::SockRef::from(socket);
  // Linux keeps twice the size asked for, the half on top for its bookkeeping.
  let want = if cfg!(target_os = "linux") {
    size.saturating_mul(2)
  } else {
    size
  };
  let recv = socket.recv_buffer_size().unwrap_or(0);
  let send = socket.send_buffer_size().unwrap_or(0);
  if recv < want || send < want {
    tracing::warn!(
      "UDP socket buffers are {recv} bytes to receive and {send} to send, below the {size} of \
       h3_socket_buffer; raise the system limit (net.core.rmem_max and net.core.wmem_max on \
       Linux) or lower h3_socket_buffer"
    );
  }
}
