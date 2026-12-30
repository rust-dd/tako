use std::time::Duration;

use tako_rs_proto::h2::conn::Config;

use super::super::UpgradeRegistry;

/// HTTP/2 limits of [`serve_connection`](crate::server_support::serve_connection).
#[derive(Clone)]
pub struct H2Options {
  /// Its `enable_connect_protocol` follows `websockets`.
  pub engine: Config,
  /// Response bytes a stream may have queued before its body is polled again.
  pub stream_buffer: usize,
  /// PING interval. A client that neither answers nor sends anything until the next one loses
  /// its connection; while the socket is full, it has three intervals to read some of it.
  pub keep_alive: Option<Duration>,
  /// A connection without a stream for 1 to 1.5 times this long gets a GOAWAY and closes;
  /// that includes one that never sends its preface.
  pub idle_timeout: Option<Duration>,
  /// A stream is reset when its client opens no window for the response bytes that wait for it for
  /// 1 to 1.5 times this long, and the connection closes when they wait for the socket.
  pub send_timeout: Option<Duration>,
  /// Response bytes waiting for a window or for a socket, process-wide, past which a connection
  /// whose peer let none of its own out for a second gets `REFUSED_STREAM` for new streams.
  pub max_stalled_bytes: Option<usize>,
  /// Where a WebSocket on a stream registers for graceful shutdown; `None` offers clients none.
  pub websockets: Option<UpgradeRegistry>,
}

impl Default for H2Options {
  fn default() -> Self {
    Self {
      engine: Config::default(),
      stream_buffer: 64 << 10,
      keep_alive: None,
      idle_timeout: None,
      send_timeout: None,
      max_stalled_bytes: Some(64 << 20),
      websockets: None,
    }
  }
}
