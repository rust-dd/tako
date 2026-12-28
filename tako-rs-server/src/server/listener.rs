//! What a running server listens on.

use std::fmt;
use std::net::SocketAddr;
#[cfg(unix)]
use std::path::PathBuf;

use super::backend::Runtime;
use super::bind::Bound;
use super::bind::Serve;
use super::bind::Socket;
use crate::config::ServerConfig;
use crate::config::Spoken;

/// A listener of a running server. It prints as the server logs it, such as
/// `HTTP/3 on 0.0.0.0:443`.
#[derive(Clone, Debug)]
pub struct Listener {
  protocol: &'static str,
  place: Option<Place>,
}

#[derive(Clone, Debug)]
enum Place {
  Socket(SocketAddr),
  #[cfg(unix)]
  Unix(PathBuf),
  #[cfg(all(target_os = "linux", feature = "vsock"))]
  Vsock {
    cid: u32,
    port: u32,
  },
}

impl Listener {
  pub(super) fn new<B: Runtime>(serve: &Serve<B>, socket: Option<&Socket>) -> Self {
    let place = socket.and_then(|socket| match socket {
      Socket::Tcp(listener) => listener.local_addr().ok().map(Place::Socket),
      #[cfg(unix)]
      Socket::Unix { path, .. } => Some(Place::Unix(path.clone())),
      #[cfg(all(target_os = "linux", feature = "vsock"))]
      Socket::Vsock(socket) => {
        let addr = socket2::SockRef::from(socket).local_addr().ok()?;
        let (cid, port) = addr.as_vsock_address()?;
        Some(Place::Vsock { cid, port })
      }
      #[cfg(feature = "http3")]
      Socket::Quic(socket, _) => socket.local_addr().ok().map(Place::Socket),
      #[cfg(feature = "udp")]
      Socket::Udp(socket) => socket.local_addr().ok().map(Place::Socket),
    });
    Self {
      protocol: serve.name(),
      place,
    }
  }

  /// What it speaks, such as `HTTP/1.1 and HTTP/2 over TLS`.
  pub fn protocol(&self) -> &'static str {
    self.protocol
  }

  /// The bound address, with the port a port-zero bind chose; Unix and vsock listeners have none.
  pub fn local_addr(&self) -> Option<SocketAddr> {
    match self.place {
      Some(Place::Socket(addr)) => Some(addr),
      #[allow(
        unreachable_patterns,
        reason = "Unix and vsock exist only on some targets"
      )]
      _ => None,
    }
  }
}

impl fmt::Display for Listener {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let Self { protocol, place } = self;
    match place {
      Some(Place::Socket(addr)) => write!(f, "{protocol} on {addr}"),
      #[cfg(unix)]
      Some(Place::Unix(path)) => write!(f, "{protocol} on {}", path.display()),
      #[cfg(all(target_os = "linux", feature = "vsock"))]
      Some(Place::Vsock { cid, port }) => write!(f, "{protocol} on vsock {cid}:{port}"),
      None => f.write_str(protocol),
    }
  }
}

/// Logs what the server listens on, and on what it runs.
pub(super) fn announce(listeners: &[Listener], on: fmt::Arguments<'_>) {
  let listeners = (listeners.iter())
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join(", ");
  tracing::info!("tako serves {listeners}; {on}");
}

/// Warns about settings that none of the listeners reads.
pub(super) fn check_settings<B: Runtime>(bound: &[Bound<B>], config: &ServerConfig, qlog: bool) {
  let mut spoken = Spoken::default();
  for bound in bound {
    bound.serve.tell(&mut spoken);
  }
  let mut unused = config.unused(spoken);
  if qlog && !spoken.http3 && !spoken.raw_quic {
    unused.push("h3_qlog_dir");
  }
  if !unused.is_empty() {
    let unused = unused.join("`, `");
    tracing::warn!("no listener of this server uses these settings: `{unused}`");
  }
}

/// Warns when `max_connections` allows more connections than the process may have files.
pub(super) fn check_file_limit<B: Runtime>(bound: &[Bound<B>], max_connections: Option<usize>) {
  let (Some(max), Some(files)) = (
    max_connections,
    tako_rs_core::server_support::open_file_limit(),
  ) else {
    return;
  };
  // A QUIC connection has no socket of its own.
  let listeners = (bound.iter()).filter(|bound| bound.serve.accepts_sockets());
  let sockets = listeners.map(|bound| bound.sockets.len()).sum::<usize>();
  let connections = u64::try_from(max.saturating_mul(sockets)).unwrap_or(u64::MAX);
  if connections > files {
    tracing::warn!(
      "`max_connections` allows {connections} connections in all, but the process may open \
       {files} files; raise its limit (`ulimit -n`, `LimitNOFILE` in systemd)"
    );
  }
}
