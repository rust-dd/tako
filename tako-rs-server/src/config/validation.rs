use std::fmt;
use std::time::Instant;

use super::ServerConfig;

/// Invalid server configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerConfigError {
  field: &'static str,
  reason: &'static str,
}

impl ServerConfigError {
  const fn new(field: &'static str, reason: &'static str) -> Self {
    Self { field, reason }
  }

  pub const fn field(&self) -> &'static str {
    self.field
  }

  pub const fn reason(&self) -> &'static str {
    self.reason
  }
}

impl fmt::Display for ServerConfigError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "{} {}", self.field, self.reason)
  }
}

impl std::error::Error for ServerConfigError {}

impl From<ServerConfigError> for std::io::Error {
  fn from(error: ServerConfigError) -> Self {
    Self::new(std::io::ErrorKind::InvalidInput, error)
  }
}

impl ServerConfig {
  /// Validates limits and deadlines before startup, and the size in `TAKO_MEMORY_BUDGET`.
  ///
  /// Zero shutdown, half-close and handshake deadlines expire immediately; zero disables HTTP/3
  /// idle timeout.
  /// Protocol stream, header, and send-buffer limits may also be zero.
  pub fn validate(&self) -> Result<(), ServerConfigError> {
    if let Some(limit) = self.max_connections
      && (limit == 0 || limit > tokio::sync::Semaphore::MAX_PERMITS)
    {
      return Err(ServerConfigError::new(
        "max_connections",
        "must be between 1 and tokio::sync::Semaphore::MAX_PERMITS",
      ));
    }

    if self.h2_max_send_buf_size > u32::MAX as usize {
      return Err(ServerConfigError::new(
        "h2_max_send_buf_size",
        "must be at most u32::MAX",
      ));
    }

    if let Some(size) = self.h3_socket_buffer
      && (size == 0 || i32::try_from(size).is_err())
    {
      return Err(ServerConfigError::new(
        "h3_socket_buffer",
        "must be between 1 and i32::MAX",
      ));
    }

    for (field, window) in [
      ("h3_send_window", self.h3_send_window),
      ("h3_receive_window", self.h3_receive_window),
      ("h3_stream_receive_window", self.h3_stream_receive_window),
    ] {
      if window == 0 || window as u64 > (1 << 62) - 1 {
        return Err(ServerConfigError::new(
          field,
          "must be between 1 and 2^62 - 1, the largest QUIC integer",
        ));
      }
    }

    if let Some(timeout) = self.h3_max_idle_timeout
      && timeout.as_millis() > (1_u128 << 62) - 1
    {
      return Err(ServerConfigError::new(
        "h3_max_idle_timeout",
        "must fit in a QUIC variable-length integer of milliseconds",
      ));
    }

    tako_rs_core::budget::check_env()
      .map_err(|reason| ServerConfigError::new(tako_rs_core::budget::MEMORY_BUDGET_ENV, reason))?;

    let now = Instant::now();
    for (field, timeout) in [
      ("drain_timeout", Some(self.drain_timeout)),
      ("shutdown_delay", Some(self.shutdown_delay)),
      ("header_read_timeout", self.header_read_timeout),
      ("half_close_timeout", self.half_close_timeout),
      ("send_timeout", self.send_timeout),
      ("h2_keep_alive_interval", self.h2_keep_alive_interval),
      ("h3_max_idle_timeout", self.h3_max_idle_timeout),
      ("h3_goaway_grace", Some(self.h3_goaway_grace)),
      ("proxy_read_timeout", Some(self.proxy_read_timeout)),
      ("tls_handshake_timeout", Some(self.tls_handshake_timeout)),
    ] {
      if let Some(timeout) = timeout
        && now.checked_add(timeout).is_none()
      {
        return Err(ServerConfigError::new(
          field,
          "exceeds the monotonic clock's range",
        ));
      }
    }

    Ok(())
  }
}
