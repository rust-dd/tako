use super::ServerConfig;

/// What the listeners of a server speak.
#[derive(Clone, Copy, Debug, Default)]
#[allow(
  clippy::struct_excessive_bools,
  reason = "any of them can come together"
)]
pub(crate) struct Spoken {
  pub(crate) http1: bool,
  pub(crate) http2: bool,
  pub(crate) http3: bool,
  pub(crate) raw_quic: bool,
  pub(crate) tls: bool,
  pub(crate) proxy: bool,
}

impl ServerConfig {
  /// Settings that differ from their default but concern a protocol that no listener speaks.
  pub(crate) fn unused(&self, spoken: Spoken) -> Vec<&'static str> {
    let default = Self::default();
    macro_rules! changed {
      ($($used:expr => $($field:ident)+,)+) => {
        [$($((stringify!($field), !$used && self.$field != default.$field)),+),+]
      };
    }
    let fields = changed! {
      spoken.http1 => keep_alive half_close_timeout,
      (spoken.http1 || spoken.http2) => header_read_timeout,
      (spoken.http1 || spoken.http2 || spoken.http3) => send_timeout,
      (spoken.http2 || spoken.http3) => websocket_streams,
      spoken.http2 => h2_max_concurrent_streams h2_max_header_list_size h2_max_send_buf_size
        h2_keep_alive_interval h2_max_stalled_bytes,
      (spoken.http3 || spoken.raw_quic) => h3_max_concurrent_bidi_streams
        h3_max_concurrent_uni_streams h3_max_idle_timeout h3_send_window h3_receive_window
        h3_stream_receive_window h3_congestion h3_use_retry h3_goaway_grace h3_socket_buffer,
      spoken.http3 => h3_enable_datagrams,
      spoken.tls => tls_handshake_timeout,
      spoken.proxy => proxy_read_timeout,
    };
    (fields.into_iter())
      .filter_map(|(field, unused)| unused.then_some(field))
      .collect()
  }
}
