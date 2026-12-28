use tako_rs_core::server_support::H2Options;

use crate::ServerConfig;

/// The HTTP/2 limits of `config`, shared by the TLS and cleartext transports.
pub(crate) fn h2_options(config: &ServerConfig) -> H2Options {
  let mut options = H2Options::default();
  options.engine.max_concurrent_streams = config.h2_max_concurrent_streams;
  options.engine.max_header_list_size = config.h2_max_header_list_size;
  options.stream_buffer = config.h2_max_send_buf_size;
  options.keep_alive = config
    .h2_keep_alive_interval
    .filter(|interval| !interval.is_zero());
  options.idle_timeout = config
    .header_read_timeout
    .filter(|timeout| !timeout.is_zero());
  options
}
