//! QUIC settings the HTTP/3 and raw QUIC listeners share: transport limits, congestion control
//! and qlog, on `quinn-proto` types that every QUIC endpoint here takes.

mod config;
#[cfg(feature = "http3-qlog")]
mod qlog;

pub(crate) use config::ConnectionConfig;

/// A raw QUIC endpoint with the config of its connections.
pub(crate) struct BoundEndpoint<E> {
  pub(crate) endpoint: E,
  pub(crate) connections: std::sync::Arc<ConnectionConfig>,
}
