//! What the driver asks of a socket beyond reading and writing.

use super::Driver;
use super::SendFile;

/// The calls that [`serve_connection`](crate::server_support::serve_connection) may make on `S`.
pub struct SocketCalls<S> {
  /// Sends large files, for a socket that takes bytes as they are.
  pub send_file: Option<SendFile<S>>,
  /// Lets the drop of the socket reset the connection. Without it, a client of HTTP/1.0 takes a
  /// body that was cut off for a whole one.
  pub reset_on_drop: Option<fn(&S)>,
}

impl<S> Default for SocketCalls<S> {
  fn default() -> Self {
    Self {
      send_file: None,
      reset_on_drop: None,
    }
  }
}

/// What the end of the connection means to the client.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Close {
  /// Nothing: every body has its own end.
  Plain,
  /// The end of a body, which is not complete.
  CutsBody,
  /// The end of a body, which is on its way out.
  EndsBody,
}

impl<S, M, F> Drop for Driver<S, M, F> {
  fn drop(&mut self) {
    if self.close != Close::Plain
      && let (Some(io), Some(reset)) = (&self.io, self.calls.reset_on_drop)
    {
      reset(io);
    }
  }
}
