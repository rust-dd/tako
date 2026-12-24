//! Listening sockets inherited through systemd, s6 or catflap socket activation (`LISTEN_FDS`);
//! indexes follow the order the unit file declares them in. Pass them to `listen` as addresses.
//!
//! # Example (systemd)
//!
//! ```rust,no_run
//! # #[cfg(not(feature = "compio"))]
//! # fn _ex() -> Result<(), Box<dyn std::error::Error>> {
//! use tako_rs_core::router::Router;
//! use tako_rs_server::socket_activation::ListenFds;
//! use tako_rs_server::{Backend, Http1, Server};
//!
//! let mut fds = ListenFds::from_env();
//! let listener = match fds.tcp_listener(0)? {
//!   Some(listener) => listener,
//!   None => std::net::TcpListener::bind("0.0.0.0:8080")?,
//! };
//! Server::builder()
//!   .thread_per_core(Backend::Tokio)
//!   .listen(Http1, listener)
//!   .serve(Router::new())?;
//! # Ok(())
//! # }
//! ```

use std::io;

/// Inherited sockets, taken one at a time by index.
pub struct ListenFds(listenfd::ListenFd);

impl std::fmt::Debug for ListenFds {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ListenFds")
      .field("len", &self.0.len())
      .finish()
  }
}

impl ListenFds {
  /// Reads `LISTEN_FDS` and `LISTEN_PID`, or the s6 and catflap equivalents.
  #[must_use]
  pub fn from_env() -> Self {
    Self(listenfd::ListenFd::from_env())
  }

  /// Number of inherited file descriptors.
  #[must_use]
  pub fn len(&self) -> usize {
    self.0.len()
  }

  /// True when no descriptor was inherited.
  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.0.len() == 0
  }

  /// Takes the TCP listener at `index`: `Ok(None)` when nothing is left there, an error when it
  /// holds another kind of socket.
  pub fn tcp_listener(&mut self, index: usize) -> io::Result<Option<std::net::TcpListener>> {
    self.0.take_tcp_listener(index)
  }

  /// Takes the Unix listener at `index`: `Ok(None)` when nothing is left there, an error when it
  /// holds another kind of socket.
  #[cfg(unix)]
  pub fn unix_listener(
    &mut self,
    index: usize,
  ) -> io::Result<Option<std::os::unix::net::UnixListener>> {
    self.0.take_unix_listener(index)
  }

  /// Takes the UDP socket at `index`, e.g. from systemd's `ListenDatagram=`: `Ok(None)` when
  /// nothing is left there, an error when it holds another kind of socket.
  pub fn udp_socket(&mut self, index: usize) -> io::Result<Option<std::net::UdpSocket>> {
    self.0.take_udp_socket(index)
  }
}
