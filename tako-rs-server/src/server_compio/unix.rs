//! Unix domain socket binding for the compio raw listener.

use std::io;
use std::path::Path;

use tako_rs_core::conn_info::UnixPeerAddr;

use crate::unix_path;

/// Binds `path`, replacing a stale socket file but never a live socket or a
/// non-socket file. `@`-prefixed paths bind the Linux abstract namespace.
pub(crate) async fn bind_listener(path: &Path) -> io::Result<compio::net::UnixListener> {
  compio::net::UnixListener::from_std(unix_path::bind_listener(path)?)
}

/// Peer address of an accepted connection, from its bound path if any.
pub(crate) fn peer_addr(path: Option<&Path>) -> UnixPeerAddr {
  UnixPeerAddr {
    path: path.map(Path::to_path_buf),
  }
}
