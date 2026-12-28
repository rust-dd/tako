use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;

use bytes::Bytes;
use quinn_proto::ConnectionError;
use quinn_proto::VarInt;

use crate::quic::BidiStream;
use crate::quic::DatagramError;
use crate::quic::RecvStream;
use crate::quic::SendStream;
use crate::quic::Session;

/// A QUIC connection with datagrams on, for peers that speak neither HTTP/3 nor WebTransport.
/// Clones share it; it ends when the handler returns, and closes once its streams are delivered.
#[derive(Clone)]
pub struct RawQuicSession {
  inner: Arc<Shared>,
}

/// Why a raw QUIC connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum QuicError {
  /// The peer closed the connection with an application error code and reason.
  Closed { code: u64, reason: Bytes },
  /// This side closed it: with `close`, by the handler's return, or at the server's shutdown.
  LocallyClosed,
  /// Nothing came from the peer for longer than the idle timeout.
  TimedOut,
  /// The peer reset the connection, as after a restart.
  Reset,
  /// Either side's QUIC stack aborted the connection over a protocol error.
  Transport(String),
}

impl fmt::Display for QuicError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Closed { code, reason } => write!(
        formatter,
        "closed by peer with code {code}: {}",
        String::from_utf8_lossy(reason)
      ),
      Self::LocallyClosed => formatter.write_str("closed"),
      Self::TimedOut => formatter.write_str("timed out"),
      Self::Reset => formatter.write_str("reset by peer"),
      Self::Transport(reason) => formatter.write_str(reason),
    }
  }
}

impl std::error::Error for QuicError {}

impl QuicError {
  pub(super) fn lost(reason: ConnectionError) -> Self {
    match reason {
      ConnectionError::ApplicationClosed(close) => Self::Closed {
        code: close.error_code.into_inner(),
        reason: close.reason,
      },
      ConnectionError::TimedOut => Self::TimedOut,
      ConnectionError::Reset => Self::Reset,
      ConnectionError::LocallyClosed => Self::LocallyClosed,
      other => Self::Transport(other.to_string()),
    }
  }
}

/// What a session's handles and the driver share.
pub(super) struct Shared {
  pub(super) quic: Session,
  error: OnceLock<QuicError>,
  /// A close the handles asked for, for the driver to send.
  close: Mutex<Option<(VarInt, Bytes)>>,
}

impl Shared {
  pub(super) fn new(quic: Session) -> Arc<Self> {
    Arc::new(Self {
      quic,
      error: OnceLock::new(),
      close: Mutex::new(None),
    })
  }

  /// Ends the session with `error` unless it already ended.
  pub(super) fn end(&self, error: QuicError) {
    let _ = self.error.set(error);
    self.quic.end();
  }

  pub(super) fn take_close(&self) -> Option<(VarInt, Bytes)> {
    self
      .close
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .take()
  }
}

impl RawQuicSession {
  pub(super) fn new(inner: Arc<Shared>) -> Self {
    Self { inner }
  }

  pub fn remote_address(&self) -> SocketAddr {
    self.inner.quic.remote()
  }

  /// Waits for the next bidirectional stream the peer opens.
  pub async fn accept_bi(&self) -> Result<BidiStream, QuicError> {
    self
      .inner
      .quic
      .accept_bi()
      .await
      .ok_or_else(|| self.error())
  }

  /// Waits for the next unidirectional stream the peer opens.
  pub async fn accept_uni(&self) -> Result<RecvStream, QuicError> {
    self
      .inner
      .quic
      .accept_uni()
      .await
      .ok_or_else(|| self.error())
  }

  /// Opens a bidirectional stream once the peer's stream limit allows one.
  pub async fn open_bi(&self) -> Result<BidiStream, QuicError> {
    self.inner.quic.open_bi().await.ok_or_else(|| self.error())
  }

  /// Opens a unidirectional stream once the peer's stream limit allows one.
  pub async fn open_uni(&self) -> Result<SendStream, QuicError> {
    self.inner.quic.open_uni().await.ok_or_else(|| self.error())
  }

  /// Waits for the next datagram; the oldest of 64 unread ones goes when another arrives.
  pub async fn read_datagram(&self) -> Result<Bytes, QuicError> {
    self
      .inner
      .quic
      .read_datagram()
      .await
      .ok_or_else(|| self.error())
  }

  /// Queues an unreliable datagram, which may arrive out of order or not at all; past 1 MiB of
  /// unsent ones the oldest are dropped.
  pub fn send_datagram(&self, data: Bytes) -> Result<(), DatagramError> {
    self.inner.quic.send_datagram(data)
  }

  /// Closes the connection at once with an application error code and reason; data not yet
  /// delivered is lost.
  pub fn close(&self, code: u32, reason: &[u8]) {
    if self.inner.error.set(QuicError::LocallyClosed).is_ok() {
      *self
        .inner
        .close
        .lock()
        .unwrap_or_else(PoisonError::into_inner) =
        Some((VarInt::from_u32(code), Bytes::copy_from_slice(reason)));
      self.inner.quic.end();
      self.inner.quic.wake_driver();
    }
  }

  /// Resolves once the session ends, with why.
  pub async fn closed(&self) -> QuicError {
    self.inner.quic.ended().await;
    self.error()
  }

  fn error(&self) -> QuicError {
    self
      .inner
      .error
      .get()
      .cloned()
      .unwrap_or(QuicError::LocallyClosed)
  }
}
