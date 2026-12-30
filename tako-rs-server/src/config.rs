//! Limits and timeouts shared by every server transport.

use std::time::Duration;

#[cfg(any(feature = "http2", feature = "http3"))]
use tako_rs_core::server_support::UpgradeRegistry;
#[cfg(any(feature = "http2", feature = "http3"))]
use tako_rs_core::server_support::WEBSOCKETS;

mod setters;
mod unused;
mod validation;
pub(crate) use unused::Spoken;
pub use validation::ServerConfigError;

/// QUIC congestion controller of HTTP/3 and raw QUIC connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum H3Congestion {
  /// CUBIC — the default and the most widely deployed.
  #[default]
  Cubic,
  /// `NewReno` — older, conservative.
  NewReno,
  /// BBR — bandwidth-delay-product based; suits high-bandwidth, lossy links.
  Bbr,
}

/// Limits and timeouts shared by every transport; pass it to the server builder's `config`.
///
/// ```
/// use std::time::Duration;
/// use tako_rs_server::ServerConfig;
///
/// let config = ServerConfig::default()
///   .drain_timeout(Duration::from_secs(10))
///   .max_connections(10_000);
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
#[allow(
  clippy::struct_excessive_bools,
  reason = "each switches one thing on or off"
)]
pub struct ServerConfig {
  /// How long shutdown waits for in-flight connections before aborting them, 30 s by default.
  pub drain_timeout: Duration,
  /// How long the server still accepts connections after Ctrl+C or SIGTERM, so that load
  /// balancers see it fail its health checks first. A second signal ends the wait.
  pub shutdown_delay: Duration,
  /// How long an HTTP/1.1 or HTTP/2 connection may have no request in flight and take no response
  /// bytes; it closes after 1 to 1.5 times this (30 s; `None` or zero disables it).
  pub header_read_timeout: Option<Duration>,
  /// How long an HTTP/1.1 request goes on without a response byte once its client closed its
  /// side, 30 s by default; `None` waits forever, zero drops the request at once.
  pub half_close_timeout: Option<Duration>,
  /// How long a client may take no byte of a response that waits for it. The response is cut off
  /// after 1 to 1.5 times this (60 s; `None` or zero disables it): HTTP/1.1 closes the
  /// connection, HTTP/2 and HTTP/3 reset the stream.
  pub send_timeout: Option<Duration>,
  /// HTTP/1 keep-alive (default `true`).
  pub keep_alive: bool,
  /// Lets a WebSocket be a stream of an HTTP/2 or HTTP/3 connection (default `true`), with the
  /// `ws` feature. Otherwise a client opens an HTTP/1.1 connection for each.
  pub websocket_streams: bool,

  /// HTTP/2 `SETTINGS_MAX_CONCURRENT_STREAMS` cap.
  pub h2_max_concurrent_streams: u32,
  /// HTTP/2 `SETTINGS_MAX_HEADER_LIST_SIZE` cap (bytes).
  pub h2_max_header_list_size: u32,
  /// HTTP/2 send-buffer cap per stream (bytes).
  pub h2_max_send_buf_size: usize,
  /// HTTP/2 keep-alive PING interval; a client silent from one PING to the next loses its
  /// connection. `None` or zero disables.
  pub h2_keep_alive_interval: Option<Duration>,
  /// HTTP/2 response bytes waiting for a window or a socket, process-wide, past which a stalled
  /// connection's new streams get `REFUSED_STREAM` before their handler (64 MiB; `None` disables).
  pub h2_max_stalled_bytes: Option<usize>,
  /// Cap on concurrent client-initiated bidirectional QUIC streams: HTTP/3 requests and
  /// WebTransport streams.
  pub h3_max_concurrent_bidi_streams: u32,
  /// Cap on concurrent client-initiated unidirectional QUIC streams; HTTP/3 listeners allow at
  /// least 3, for the client's control and QPACK streams.
  pub h3_max_concurrent_uni_streams: u32,
  /// Idle timeout without QUIC packets in either direction, 30 s by default; zero disables it
  /// and `None` also means 30 s.
  pub h3_max_idle_timeout: Option<Duration>,
  /// Most bytes one QUIC connection holds until the client acknowledges them, 4 MiB by default:
  /// 335 Mbit/s at 100 ms. It gets more than 64 KiB when it needs it and the memory budget allows.
  pub h3_send_window: usize,
  /// Most received bytes one QUIC connection holds until they are read, 8 MiB by default: 670
  /// Mbit/s at 100 ms. It gets more than 64 KiB as `h3_send_window` does.
  pub h3_receive_window: usize,
  /// What one stream may take of `h3_receive_window`, 1 MiB by default: 84 Mbit/s at 100 ms.
  pub h3_stream_receive_window: usize,
  /// HTTP/3 congestion controller, CUBIC by default.
  pub h3_congestion: H3Congestion,
  /// QUIC datagrams (RFC 9221) on HTTP/3 connections; always on with `webtransport`, whose
  /// sessions require them, and on raw `Quic` listeners.
  pub h3_enable_datagrams: bool,
  /// Sends a QUIC Retry to every unvalidated client address, which stops spoofed-source
  /// amplification at the cost of one round-trip per new client.
  pub h3_use_retry: bool,
  /// How long in-flight HTTP/3 streams may finish after a connection's GOAWAY, and a session's
  /// streams after its WebTransport or raw QUIC handler returns; capped at `drain_timeout`.
  pub h3_goaway_grace: Duration,
  /// `SO_RCVBUF` and `SO_SNDBUF` of HTTP/3 and raw QUIC sockets, 2 MiB by default; `None` keeps
  /// the kernel's. Linux caps them at `net.core.rmem_max` and `wmem_max`, and the server warns.
  pub h3_socket_buffer: Option<usize>,
  /// Cap on concurrent connections, `None` for none; an upgraded connection such as a WebSocket
  /// counts until its socket closes. Raw TCP, Unix and QUIC connections count until their
  /// handler returns. Holds for each listener and, thread-per-core, for each worker.
  /// On raw UDP, caps active datagram handlers; excess datagrams are dropped without queuing.
  /// A configured limit must be positive and at most [`tokio::sync::Semaphore::MAX_PERMITS`].
  pub max_connections: Option<usize>,
  /// Read deadline applied before the PROXY protocol header is parsed, 10 s by default.
  pub proxy_read_timeout: Duration,
  /// Deadline for the client's TLS handshake, 10 s by default, so a stalled one (TLS slowloris)
  /// cannot hold a `max_connections` slot.
  pub tls_handshake_timeout: Duration,
  /// Backoff schedule for `accept()` errors such as EMFILE, and for UDP receive errors such as
  /// ENOBUFS that leave the socket open.
  pub accept_backoff: AcceptBackoff,
}

impl Default for ServerConfig {
  fn default() -> Self {
    Self {
      drain_timeout: Duration::from_secs(30),
      shutdown_delay: Duration::ZERO,
      header_read_timeout: Some(Duration::from_secs(30)),
      half_close_timeout: Some(Duration::from_secs(30)),
      send_timeout: Some(Duration::from_secs(60)),
      keep_alive: true,
      websocket_streams: true,
      h2_max_concurrent_streams: 100,
      h2_max_header_list_size: 16 * 1024,
      h2_max_send_buf_size: 1024 * 1024,
      h2_keep_alive_interval: None,
      h2_max_stalled_bytes: Some(64 << 20),
      h3_max_concurrent_bidi_streams: 100,
      h3_max_concurrent_uni_streams: 8,
      h3_max_idle_timeout: Some(Duration::from_secs(30)),
      h3_send_window: 4 << 20,
      h3_receive_window: 8 << 20,
      h3_stream_receive_window: 1 << 20,
      h3_congestion: H3Congestion::default(),
      h3_enable_datagrams: false,
      h3_use_retry: false,
      h3_goaway_grace: Duration::from_secs(10),
      h3_socket_buffer: Some(2 << 20),
      max_connections: None,
      proxy_read_timeout: Duration::from_secs(10),
      tls_handshake_timeout: Duration::from_secs(10),
      accept_backoff: AcceptBackoff::new(),
    }
  }
}

#[cfg(any(feature = "http2", feature = "http3"))]
impl ServerConfig {
  /// Where a WebSocket on a stream registers, if clients are offered that.
  pub(crate) fn websockets(&self, upgrades: UpgradeRegistry) -> Option<UpgradeRegistry> {
    (self.websocket_streams && WEBSOCKETS).then_some(upgrades)
  }
}

/// Exponential backoff for accept and UDP receive loops, whose errors (e.g. `EMFILE`) are transient
/// rather than fatal to the listener.
#[derive(Debug, Clone, Copy)]
pub struct AcceptBackoff {
  current: Duration,
  max: Duration,
}

impl Default for AcceptBackoff {
  fn default() -> Self {
    Self::new()
  }
}

impl AcceptBackoff {
  /// Starts at 5 ms and doubles up to 1 s.
  #[must_use]
  pub const fn new() -> Self {
    Self {
      current: Duration::from_millis(5),
      max: Duration::from_secs(1),
    }
  }

  /// Resets the schedule after a successful accept.
  #[inline]
  pub fn reset(&mut self) {
    self.current = Duration::from_millis(5);
  }

  /// Sleeps for the current backoff on the caller's runtime and doubles it up to the cap.
  pub async fn sleep_and_grow(&mut self) {
    let d = self.current_and_grow();
    tako_rs_core::rt::sleep(d).await;
  }

  /// Returns the current backoff and doubles it up to the cap, for loops that sleep on a timer
  /// of their own.
  pub fn current_and_grow(&mut self) -> Duration {
    let d = self.current;
    self.current = (self.current * 2).min(self.max);
    d
  }
}
