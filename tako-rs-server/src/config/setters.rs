use std::time::Duration;

use super::AcceptBackoff;
use super::H3Congestion;
use super::ServerConfig;

macro_rules! setters {
  ($($field:ident: $value:ty,)+) => {
    impl ServerConfig {
      $(
        #[doc = concat!("Sets the field `", stringify!($field), "`.")]
        #[must_use]
        pub fn $field(mut self, $field: $value) -> Self {
          self.$field = $field.into();
          self
        }
      )+
    }
  };
}

setters! {
  drain_timeout: Duration,
  shutdown_delay: Duration,
  header_read_timeout: impl Into<Option<Duration>>,
  half_close_timeout: impl Into<Option<Duration>>,
  send_timeout: impl Into<Option<Duration>>,
  keep_alive: bool,
  websocket_streams: bool,
  h2_max_concurrent_streams: u32,
  h2_max_header_list_size: u32,
  h2_max_send_buf_size: usize,
  h2_keep_alive_interval: impl Into<Option<Duration>>,
  h2_max_stalled_bytes: impl Into<Option<usize>>,
  h3_max_concurrent_bidi_streams: u32,
  h3_max_concurrent_uni_streams: u32,
  h3_max_idle_timeout: impl Into<Option<Duration>>,
  h3_send_window: usize,
  h3_receive_window: usize,
  h3_stream_receive_window: usize,
  h3_congestion: H3Congestion,
  h3_enable_datagrams: bool,
  h3_use_retry: bool,
  h3_goaway_grace: Duration,
  h3_socket_buffer: impl Into<Option<usize>>,
  max_connections: impl Into<Option<usize>>,
  proxy_read_timeout: Duration,
  tls_handshake_timeout: Duration,
  accept_backoff: AcceptBackoff,
}
