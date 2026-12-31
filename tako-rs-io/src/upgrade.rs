//! Connections and streams handed over after a `101 Switching Protocols` response.

use std::fmt;
use std::future::Future;
use std::io;
use std::io::IoSlice;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use bytes::Buf;
use bytes::Bytes;
use parking_lot::Mutex;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use tokio::sync::oneshot;

/// Resolves to the connection once its `101` response is taken. HTTP/1.1 requests that ask for an
/// upgrade carry one in their extensions, as does a WebSocket on an HTTP/2 or HTTP/3 stream.
#[derive(Debug, Clone)]
pub struct OnUpgrade(Arc<Mutex<oneshot::Receiver<Upgraded>>>);

/// The connection was not handed over: the response was not `101`, or it closed first.
#[derive(Debug)]
pub struct UpgradeFailed;

impl fmt::Display for UpgradeFailed {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("connection was not upgraded")
  }
}

impl std::error::Error for UpgradeFailed {}

/// Takes the upgrade handle out of a request; `None` when the request did not ask for one.
pub fn on<B>(request: &mut http::Request<B>) -> Option<OnUpgrade> {
  request.extensions_mut().remove::<OnUpgrade>()
}

#[doc(hidden)]
pub fn pending() -> (oneshot::Sender<Upgraded>, OnUpgrade) {
  let (sender, receiver) = oneshot::channel();
  (sender, OnUpgrade(Arc::new(Mutex::new(receiver))))
}

impl Future for OnUpgrade {
  type Output = Result<Upgraded, UpgradeFailed>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    Pin::new(&mut *self.0.lock())
      .poll(cx)
      .map_err(|_| UpgradeFailed)
  }
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// An upgraded connection, or the stream of one; bytes the client sent after its request head are
/// read first.
pub struct Upgraded {
  io: Box<dyn Io>,
  read: Bytes,
}

impl fmt::Debug for Upgraded {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Upgraded")
      .field("buffered", &self.read.len())
      .finish_non_exhaustive()
  }
}

impl Upgraded {
  #[doc(hidden)]
  pub fn new<S>(io: S, read: Bytes) -> Self
  where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  {
    Self {
      io: Box::new(io),
      read,
    }
  }
}

impl AsyncRead for Upgraded {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    let this = self.get_mut();
    if this.read.is_empty() {
      return Pin::new(&mut this.io).poll_read(cx, buf);
    }
    let len = this.read.len().min(buf.remaining());
    buf.put_slice(&this.read[..len]);
    this.read.advance(len);
    Poll::Ready(Ok(()))
  }
}

impl AsyncWrite for Upgraded {
  fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
    Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
  }

  fn poll_write_vectored(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    Pin::new(&mut self.get_mut().io).poll_write_vectored(cx, bufs)
  }

  fn is_write_vectored(&self) -> bool {
    self.io.is_write_vectored()
  }

  fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Pin::new(&mut self.get_mut().io).poll_flush(cx)
  }

  fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
  }
}
