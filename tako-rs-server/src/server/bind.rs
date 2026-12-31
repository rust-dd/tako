//! Turns `listen` calls into sockets bound for every worker, before any worker starts.

#[cfg(any(feature = "http3", feature = "udp"))]
use std::io;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(feature = "http3")]
use std::sync::Arc;

use super::backend::Runtime;
use super::handle::ServerError;
#[cfg(feature = "http3")]
use super::handler::QuicHandler;
use super::handler::TcpHandler;
#[cfg(feature = "udp")]
use super::handler::UdpHandler;
#[cfg(unix)]
use super::handler::UnixHandler;
use super::listen::Address;
use super::listen::Kind;
use super::listen::Spec;
use super::listen::Where;
use super::socket;
use crate::config::Spoken;
use crate::serve::Protocol;
#[cfg(unix)]
use crate::unix_path::SocketFile;

/// What a bound listener serves.
pub(crate) enum Serve<B: Runtime> {
  Http(Protocol),
  #[cfg(feature = "http3")]
  H3(Arc<crate::quic::ConnectionConfig>),
  Tcp(TcpHandler<B>),
  #[cfg(feature = "udp")]
  Udp(UdpHandler<B>),
  #[cfg(unix)]
  RawUnix(UnixHandler<B>),
  #[cfg(feature = "http3")]
  Quic(Arc<crate::quic::ConnectionConfig>, QuicHandler),
}

impl<B: Runtime> Serve<B> {
  pub(super) fn name(&self) -> &'static str {
    match self {
      Self::Http(protocol) => protocol.name(),
      #[cfg(feature = "http3")]
      Self::H3(_) => "HTTP/3",
      Self::Tcp(_) => "raw TCP",
      #[cfg(feature = "udp")]
      Self::Udp(_) => "raw UDP",
      #[cfg(unix)]
      Self::RawUnix(_) => "raw Unix",
      #[cfg(feature = "http3")]
      Self::Quic(..) => "raw QUIC",
    }
  }

  /// Adds what it speaks to `spoken`.
  pub(super) fn tell(&self, spoken: &mut Spoken) {
    match self {
      Self::Http(protocol) => protocol.tell(spoken),
      #[cfg(feature = "http3")]
      Self::H3(_) => spoken.http3 = true,
      #[cfg(feature = "http3")]
      Self::Quic(..) => spoken.raw_quic = true,
      _ => {}
    }
  }

  /// Whether each of its connections has a socket of its own.
  pub(super) fn accepts_sockets(&self) -> bool {
    match self {
      #[cfg(feature = "http3")]
      Self::H3(_) | Self::Quic(..) => false,
      #[cfg(feature = "udp")]
      Self::Udp(_) => false,
      _ => true,
    }
  }
}

/// One worker's socket for a listener.
pub(crate) enum Socket {
  Tcp(std::net::TcpListener),
  #[cfg(unix)]
  Unix {
    /// One worker holds the file of a socket that this server bound.
    file: Option<SocketFile>,
    listener: std::os::unix::net::UnixListener,
    path: PathBuf,
  },
  #[cfg(all(target_os = "linux", feature = "vsock"))]
  Vsock(std::os::fd::OwnedFd),
  #[cfg(feature = "http3")]
  Quic(std::net::UdpSocket, crate::quic::Seat),
  #[cfg(feature = "udp")]
  Udp(std::net::UdpSocket),
}

/// A listener with one socket per worker.
pub(crate) struct Bound<B: Runtime> {
  pub(crate) serve: Serve<B>,
  pub(crate) sockets: Vec<Socket>,
}

/// Binds every listener for `workers` workers.
pub(crate) fn bind<B: Runtime>(
  listeners: Vec<(Spec<B>, Address)>,
  workers: usize,
  #[cfg_attr(not(feature = "http3"), allow(unused_variables))] quic_drivers: usize,
  backlog: i32,
  #[cfg_attr(not(feature = "http3"), allow(unused_variables))] config: &crate::ServerConfig,
  #[cfg(feature = "http3-qlog")] qlog_dir: Option<&std::path::Path>,
) -> Result<Vec<Bound<B>>, ServerError> {
  if listeners.is_empty() {
    return Err("a server needs at least one `listen` call".into());
  }
  let mut bound = Vec::with_capacity(listeners.len());
  for (spec, Address(place)) in listeners {
    let serve = serve(
      spec.0,
      config,
      #[cfg(feature = "http3-qlog")]
      qlog_dir,
    )?;
    let sockets = match serve {
      #[cfg(feature = "http3")]
      Serve::H3(_) | Serve::Quic(..) => quic_sockets(place, quic_drivers, workers == 1, config)?,
      #[cfg(feature = "udp")]
      Serve::Udp(_) => {
        let readers = if B::SHARES_UDP { workers } else { 1 };
        datagram_sockets(place, readers, None, true)?
          .into_iter()
          .map(Socket::Udp)
          .collect()
      }
      _ => stream_sockets(&serve, place, workers, backlog)?,
    };
    bound.push(Bound { serve, sockets });
  }
  Ok(bound)
}

#[cfg_attr(not(feature = "tls"), allow(clippy::unnecessary_wraps))]
fn serve<B: Runtime>(
  kind: Kind<B>,
  #[cfg_attr(not(feature = "http3"), allow(unused_variables))] config: &crate::ServerConfig,
  #[cfg(feature = "http3-qlog")] qlog_dir: Option<&std::path::Path>,
) -> Result<Serve<B>, ServerError> {
  Ok(match kind {
    Kind::Http(protocol) => Serve::Http(protocol),
    #[cfg(feature = "tls")]
    Kind::Tls(cert) => Serve::Http(Protocol::Tls(crate::build_rustls_server_config(
      &cert,
      tcp_alpn(),
    )?)),
    #[cfg(feature = "http3")]
    Kind::H3(cert) => {
      let tls = crate::build_rustls_server_config(&cert, vec![b"h3".to_vec()])?;
      let connections = crate::quic::ConnectionConfig::for_listener(
        &tls,
        config,
        #[cfg(feature = "http3-qlog")]
        qlog_dir,
      )?;
      Serve::H3(Arc::new(connections))
    }
    Kind::Tcp(handler) => Serve::Tcp(handler),
    #[cfg(feature = "udp")]
    Kind::Udp(handler) => Serve::Udp(handler),
    #[cfg(unix)]
    Kind::RawUnix(handler) => Serve::RawUnix(handler),
    #[cfg(feature = "http3")]
    Kind::Quic(cert, handler) => {
      let tls = crate::build_rustls_server_config(&cert, vec![b"h3".to_vec()])?;
      let connections = crate::quic::ConnectionConfig::for_raw(
        &tls,
        config,
        #[cfg(feature = "http3-qlog")]
        qlog_dir,
      )?;
      Serve::Quic(Arc::new(connections), handler)
    }
  })
}

/// ALPN of a TCP TLS listener: `h2` first when this build speaks HTTP/2.
#[cfg(feature = "tls")]
fn tcp_alpn() -> Vec<Vec<u8>> {
  let mut alpn = Vec::with_capacity(2);
  if cfg!(feature = "http2") {
    alpn.push(b"h2".to_vec());
  }
  alpn.push(b"http/1.1".to_vec());
  alpn
}

fn stream_sockets<B: Runtime>(
  serve: &Serve<B>,
  place: Where,
  workers: usize,
  backlog: i32,
) -> Result<Vec<Socket>, ServerError> {
  #[cfg_attr(not(unix), allow(unused_variables))]
  let tcp_only = match serve {
    Serve::Tcp(_) => Some("raw TCP handlers"),
    #[cfg(feature = "proxy-protocol")]
    Serve::Http(Protocol::ProxyHttp1) => Some("PROXY protocol listeners"),
    _ => None,
  };
  #[cfg(unix)]
  if matches!(serve, Serve::RawUnix(_)) && !matches!(place, Where::Unix(_) | Where::UnixListener(_))
  {
    return Err("raw Unix handlers need a Unix address".into());
  }
  Ok(match place {
    Where::Socket(addr) => {
      let addr = addr?;
      // Only while developing, since a restart in production can overlap on purpose.
      let shared = cfg!(debug_assertions) && addr.port() != 0 && socket::is_served(addr);
      let sockets = socket::bind_tcp_group(addr, backlog, workers)
        .map_err(|error| socket::cannot_listen(addr, &error))?;
      if shared {
        tracing::warn!("another server listens on {addr} too; a connection can reach either");
      }
      sockets.into_iter().map(Socket::Tcp).collect()
    }
    Where::Listener(listener) => {
      listener.set_nonblocking(true)?;
      let mut sockets = Vec::with_capacity(workers);
      for _ in 1..workers {
        sockets.push(Socket::Tcp(listener.try_clone()?));
      }
      sockets.insert(0, Socket::Tcp(listener));
      sockets
    }
    #[cfg(unix)]
    Where::Unix(path) => {
      if let Some(what) = tcp_only {
        return Err(format!("{what} need a TCP address").into());
      }
      let (listener, file) = crate::unix_path::bind_listener(&path)
        .map_err(|error| socket::cannot_listen(path.display(), &error))?;
      listener.set_nonblocking(true)?;
      let mut sockets = Vec::with_capacity(workers);
      for _ in 1..workers {
        sockets.push(Socket::Unix {
          file: None,
          listener: listener.try_clone()?,
          path: path.clone(),
        });
      }
      sockets.insert(
        0,
        Socket::Unix {
          file,
          listener,
          path,
        },
      );
      sockets
    }
    #[cfg(unix)]
    Where::UnixListener(listener) => {
      if let Some(what) = tcp_only {
        return Err(format!("{what} need a TCP address").into());
      }
      listener.set_nonblocking(true)?;
      let path = listener
        .local_addr()?
        .as_pathname()
        .map_or_else(|| PathBuf::from("unix"), std::path::Path::to_path_buf);
      let mut sockets = Vec::with_capacity(workers);
      for _ in 1..workers {
        sockets.push(Socket::Unix {
          file: None,
          listener: listener.try_clone()?,
          path: path.clone(),
        });
      }
      sockets.insert(
        0,
        Socket::Unix {
          file: None,
          listener,
          path,
        },
      );
      sockets
    }
    #[cfg(any(feature = "http3", feature = "udp"))]
    Where::UdpSocket(_) => return Err("HTTP, TCP and Unix listeners need a stream socket".into()),
    #[cfg(all(target_os = "linux", feature = "vsock"))]
    Where::Vsock { cid, port } => {
      if let Some(what) = tcp_only {
        return Err(format!("{what} need a TCP address").into());
      }
      if !B::VSOCK {
        return Err("compio has no vsock sockets; `Vsock` listens on `Backend::Tokio` only".into());
      }
      if workers != 1 {
        return Err("vsock listeners need the multi-threaded server".into());
      }
      let listener = socket::bind_vsock(cid, port, backlog)
        .map_err(|error| socket::cannot_listen(format_args!("vsock {cid}:{port}"), &error))?;
      vec![Socket::Vsock(listener)]
    }
  })
}

/// A socket for each QUIC driver, with the driver's seat among them; `one_server` if they share
/// its connection limit.
#[cfg(feature = "http3")]
fn quic_sockets(
  place: Where,
  drivers: usize,
  one_server: bool,
  config: &crate::ServerConfig,
) -> Result<Vec<Socket>, ServerError> {
  let sockets = datagram_sockets(place, drivers, config.h3_socket_buffer, false)?;
  let seats = crate::quic::Seat::for_sockets(&sockets, config.max_connections, one_server);
  let seated = sockets.into_iter().zip(seats);
  Ok(
    seated
      .map(|(socket, seat)| Socket::Quic(socket, seat))
      .collect(),
  )
}

/// `workers` sockets on one UDP address. A single socket, inherited or on Windows, goes to every
/// worker only when `shareable`: a QUIC driver must see every datagram of its connections.
#[cfg(any(feature = "http3", feature = "udp"))]
fn datagram_sockets(
  place: Where,
  workers: usize,
  buffer: Option<usize>,
  shareable: bool,
) -> Result<Vec<std::net::UdpSocket>, ServerError> {
  let bind = |addr, workers| {
    socket::bind_udp_group(addr, workers, buffer)
      .map_err(|error| socket::cannot_listen(format_args!("{addr} (UDP)"), &error))
  };
  let udp = match place {
    Where::Socket(addr) if cfg!(unix) => return Ok(bind(addr?, workers)?),
    Where::Socket(addr) => bind(addr?, 1)?.remove(0),
    Where::UdpSocket(udp) => udp,
    _ => {
      return Err(ServerError::from(io::Error::new(
        io::ErrorKind::InvalidInput,
        "HTTP/3, QUIC and UDP listeners need a UDP socket or address",
      )));
    }
  };
  udp.set_nonblocking(true)?;
  let mut sockets = Vec::with_capacity(workers);
  for _ in 1..if shareable { workers } else { 1 } {
    sockets.push(udp.try_clone()?);
  }
  sockets.insert(0, udp);
  Ok(sockets)
}
