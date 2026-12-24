//! Raw QUIC listeners, which hand every accepted connection to a `Quic` handler as a
//! [`RawQuicSession`], on Tokio or compio.

use std::future::Future;
use std::net::SocketAddr;

use bytes::Bytes;
#[cfg(feature = "compio")]
use compio::quic;
#[cfg(not(feature = "compio"))]
use quinn as quic;
use tako_rs_core::types::BoxError;

use crate::ServerConfig;
use crate::quic::BoundEndpoint;
use crate::quic::QuicApp;

#[cfg(feature = "compio")]
pub(crate) mod on_compio;
#[cfg(not(feature = "compio"))]
pub(crate) mod on_tokio;
#[cfg(feature = "compio")]
pub(crate) use on_compio::endpoint_on;
#[cfg(not(feature = "compio"))]
pub(crate) use on_tokio::endpoint_on;

/// A QUIC connection with datagrams on, for peers that speak neither HTTP/3 nor WebTransport.
pub struct RawQuicSession {
  conn: quic::Connection,
}

impl RawQuicSession {
  pub fn remote_address(&self) -> SocketAddr {
    self.conn.remote_address()
  }

  pub async fn accept_bi(
    &self,
  ) -> Result<(quic::SendStream, quic::RecvStream), quic::ConnectionError> {
    self.conn.accept_bi().await
  }

  pub async fn accept_uni(&self) -> Result<quic::RecvStream, quic::ConnectionError> {
    self.conn.accept_uni().await
  }

  /// Opens a bidirectional stream once the peer's stream limit allows one.
  pub async fn open_bi(
    &self,
  ) -> Result<(quic::SendStream, quic::RecvStream), quic::ConnectionError> {
    #[cfg(not(feature = "compio"))]
    let opened = self.conn.open_bi().await;
    #[cfg(feature = "compio")]
    let opened = self.conn.open_bi_wait().await;
    opened
  }

  /// Opens a unidirectional stream once the peer's stream limit allows one.
  pub async fn open_uni(&self) -> Result<quic::SendStream, quic::ConnectionError> {
    #[cfg(not(feature = "compio"))]
    let opened = self.conn.open_uni().await;
    #[cfg(feature = "compio")]
    let opened = self.conn.open_uni_wait().await;
    opened
  }

  pub async fn read_datagram(&self) -> Result<Bytes, quic::ConnectionError> {
    #[cfg(not(feature = "compio"))]
    let datagram = self.conn.read_datagram().await;
    #[cfg(feature = "compio")]
    let datagram = self.conn.recv_datagram().await;
    datagram
  }

  pub fn send_datagram(&self, data: Bytes) -> Result<(), quic::SendDatagramError> {
    self.conn.send_datagram(data)
  }

  pub fn close(&self, code: u32, reason: &[u8]) {
    self.conn.close(quic::VarInt::from_u32(code), reason);
  }

  pub fn connection(&self) -> &quic::Connection {
    &self.conn
  }
}

/// Serves `bound` until `signal`, then gives sessions the drain timeout before closing them.
#[cfg(not(feature = "compio"))]
pub(crate) async fn run_endpoint<H, F>(
  bound: BoundEndpoint<quinn::Endpoint>,
  handler: H,
  signal: impl Future<Output = ()> + Send + 'static,
  config: ServerConfig,
) -> Result<(), BoxError>
where
  H: Fn(RawQuicSession) -> F + Send + Sync + 'static,
  F: Future<Output = ()> + Send + 'static,
{
  on_tokio::accept_loop(
    bound,
    Some(signal),
    config,
    QuicApp::Raw,
    move |conn, _, _, _| handler(RawQuicSession { conn }),
  )
  .await
}

/// Serves `bound` until `signal`, then gives sessions the drain timeout before closing them.
#[cfg(feature = "compio")]
pub(crate) async fn run_endpoint<H, F>(
  bound: BoundEndpoint<compio::quic::Endpoint>,
  handler: H,
  signal: impl Future<Output = ()> + 'static,
  config: ServerConfig,
) -> Result<(), BoxError>
where
  H: Fn(RawQuicSession) -> F + 'static,
  F: Future<Output = ()> + 'static,
{
  on_compio::accept_loop(bound, signal, config, QuicApp::Raw, move |conn, _, _, _| {
    handler(RawQuicSession { conn })
  })
  .await
}
