//! QUIC settings the HTTP/3 and raw QUIC listeners share: transport limits, congestion control
//! and qlog, on `quinn-proto` types that every QUIC endpoint here takes.

mod config;
#[cfg(feature = "http3-qlog")]
mod qlog;

pub(crate) use config::ConnectionConfig;

/// What a QUIC listener serves on its connections.
#[derive(Clone, Copy)]
pub(crate) enum QuicApp {
  #[cfg(feature = "webtransport")]
  H3,
  Raw,
}

impl QuicApp {
  pub(crate) fn name(self) -> &'static str {
    match self {
      #[cfg(feature = "webtransport")]
      Self::H3 => "HTTP/3",
      Self::Raw => "QUIC",
    }
  }

  /// The `protocol` of its connection signals.
  #[cfg(feature = "signals")]
  pub(crate) fn protocol(self) -> &'static str {
    match self {
      #[cfg(feature = "webtransport")]
      Self::H3 => "h3",
      Self::Raw => "quic",
    }
  }
}

pub(crate) struct BoundEndpoint<E> {
  pub(crate) endpoint: E,
  pub(crate) connections: std::sync::Arc<ConnectionConfig>,
}
