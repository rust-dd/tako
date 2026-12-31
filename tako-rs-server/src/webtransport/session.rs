use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;

use bytes::Bytes;
use bytes::BytesMut;

use super::SessionId;
use super::WebTransportClose;
use super::capsule;
use crate::BidiStream;
use crate::DatagramError;
use crate::RecvStream;
use crate::SendStream;
use crate::quic::Session;

/// An established session, shared by its clones; the handler's return closes it and its
/// connection. Once it is closed, its methods return how it ended.
#[derive(Clone)]
pub struct WebTransportSession {
  inner: Arc<Shared>,
}

/// What a session's handles and the driver share.
pub(crate) struct Shared {
  pub(crate) quic: Session,
  id: SessionId,
  close: OnceLock<WebTransportClose>,
  /// The close capsule for the driver to send before it finishes the CONNECT stream.
  capsule: Mutex<Option<Bytes>>,
}

impl Shared {
  pub(crate) fn new(id: u64, quic: Session) -> Arc<Self> {
    Arc::new(Self {
      quic,
      id: SessionId(id),
      close: OnceLock::new(),
      capsule: Mutex::new(None),
    })
  }

  /// Ends the session with `close` unless it already ended; true the first time.
  pub(crate) fn end(&self, close: WebTransportClose) -> bool {
    let first = self.close.set(close).is_ok();
    self.quic.end();
    first
  }

  pub(crate) fn take_capsule(&self) -> Option<Bytes> {
    self
      .capsule
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .take()
  }
}

impl WebTransportSession {
  pub(crate) fn new(inner: Arc<Shared>) -> Self {
    Self { inner }
  }

  /// The id of the session, which is the stream id of its CONNECT request.
  pub fn session_id(&self) -> SessionId {
    self.inner.id
  }

  /// The client's address.
  pub fn remote_address(&self) -> SocketAddr {
    self.inner.quic.remote()
  }

  /// Waits for the next bidirectional stream the client opens; HTTP/3 requests on the same
  /// connection reach the router meanwhile.
  pub async fn accept_bi(&self) -> Result<BidiStream, WebTransportClose> {
    let stream = self.inner.quic.accept_bi().await;
    stream.ok_or_else(|| self.end())
  }

  /// Waits for the next unidirectional stream the client opens.
  pub async fn accept_uni(&self) -> Result<RecvStream, WebTransportClose> {
    let stream = self.inner.quic.accept_uni().await;
    stream.ok_or_else(|| self.end())
  }

  /// Waits for the next datagram; the oldest of 64 unread ones goes when another arrives.
  pub async fn read_datagram(&self) -> Result<Bytes, WebTransportClose> {
    let datagram = self.inner.quic.read_datagram().await;
    datagram.ok_or_else(|| self.end())
  }

  /// Opens a bidirectional stream once the client's stream limit allows one.
  pub async fn open_bi(&self) -> Result<BidiStream, WebTransportClose> {
    self.inner.quic.open_bi().await.ok_or_else(|| self.end())
  }

  /// Opens a unidirectional stream once the client's stream limit allows one.
  pub async fn open_uni(&self) -> Result<SendStream, WebTransportClose> {
    self.inner.quic.open_uni().await.ok_or_else(|| self.end())
  }

  /// Queues an unreliable datagram, which may arrive out of order or not at all; past 1 MiB of
  /// unsent ones the oldest are dropped.
  pub fn send_datagram(&self, payload: Bytes) -> Result<(), DatagramError> {
    let mut datagram = BytesMut::with_capacity(8 + payload.len());
    // RFC 9297: the quarter stream ID of the CONNECT stream comes first.
    tako_rs_proto::h3::varint::encode(self.inner.id.0 / 4, &mut datagram);
    datagram.extend_from_slice(&payload);
    self.inner.quic.send_datagram(datagram.freeze())
  }

  /// Closes the session with a code and a reason, trimmed to 1024 bytes, that the browser
  /// reports from `WebTransport.closed`.
  pub fn close(&self, code: u32, reason: &str) {
    let (capsule, reason) = capsule::encode_close(code, reason);
    if self.inner.end(WebTransportClose { code, reason }) {
      *self
        .inner
        .capsule
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(capsule);
      self.inner.quic.wake_driver();
    }
  }

  /// Resolves once the session is closed, with the code and reason of whichever side closed it
  /// first.
  pub async fn closed(&self) -> WebTransportClose {
    self.inner.quic.ended().await;
    self.end()
  }

  fn end(&self) -> WebTransportClose {
    self.inner.close.get().cloned().unwrap_or_default()
  }
}
