//! The peer address of a compio Unix-socket connection.

use std::path::Path;

use tako_rs_core::conn_info::UnixPeerAddr;

/// Peer address of an accepted connection, from its bound path if any.
pub(crate) fn peer_addr(path: Option<&Path>) -> UnixPeerAddr {
  UnixPeerAddr {
    path: path.map(Path::to_path_buf),
  }
}
