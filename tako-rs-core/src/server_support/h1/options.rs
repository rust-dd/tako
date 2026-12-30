use std::time::Duration;

use tako_rs_proto::h1::Limits;

use super::super::UpgradeRegistry;

/// HTTP/1.1 settings of [`serve_connection`](crate::server_support::serve_connection).
#[derive(Clone)]
pub struct H1Options {
  pub limits: Limits,
  /// Serves more than one request per connection.
  pub keep_alive: bool,
  /// A connection without a request in flight closes after 1 to 1.5 times this long; that
  /// includes one still sending its request head.
  pub idle_timeout: Option<Duration>,
  /// How long a request goes on without a response byte once its client closed its side;
  /// `None` for as long as it takes.
  pub half_close_timeout: Option<Duration>,
  /// The connection closes when its client takes no byte of a response that waits for it for 1 to
  /// 1.5 times this long.
  pub send_timeout: Option<Duration>,
  /// Where upgraded connections register for graceful shutdown.
  pub upgrades: Option<UpgradeRegistry>,
  /// The connection is a TCP socket without TLS, which closing ends as a client expects.
  pub plain_tcp: bool,
}

impl Default for H1Options {
  fn default() -> Self {
    Self {
      limits: Limits::default(),
      keep_alive: true,
      idle_timeout: None,
      half_close_timeout: Some(Duration::from_secs(30)),
      send_timeout: None,
      upgrades: None,
      plain_tcp: false,
    }
  }
}
