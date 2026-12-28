//! WebTransport streams with `tokio::io` and `futures::io` traits. The HTTP/3 driver moves the
//! bytes between QUIC and the queues here, so a stream may live on any task.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use bytes::Buf;
use bytes::Bytes;
use tokio::io::ReadBuf;

/// Bytes a stream buffers each way before the reader or the writer waits.
pub(crate) const WINDOW: usize = 64 << 10;

/// What a stream's handles and the driver share.
pub(crate) struct Shared {
  state: Mutex<State>,
  /// Wakes the driver for this stream.
  driver: Waker,
}

#[derive(Default)]
#[allow(
  clippy::struct_excessive_bools,
  reason = "each direction ends on its own, by either side"
)]
pub(crate) struct State {
  pub(crate) recv: VecDeque<Bytes>,
  pub(crate) recv_len: usize,
  pub(crate) fin: bool,
  pub(crate) reset: Option<u64>,
  /// The driver stopped reading for a full window.
  pub(crate) recv_blocked: bool,
  reader: Option<Waker>,
  pub(crate) reader_gone: bool,
  pub(crate) send: VecDeque<Bytes>,
  send_len: usize,
  pub(crate) finish: bool,
  pub(crate) stopped: Option<u64>,
  writer: Option<Waker>,
  pub(crate) writer_gone: bool,
  /// The connection is gone.
  pub(crate) gone: bool,
}

impl Shared {
  /// A stream whose send side starts with `header`, if any.
  pub(crate) fn new(driver: Waker, header: Option<Bytes>) -> Arc<Self> {
    let mut state = State::default();
    if let Some(header) = header {
      state.send_len = header.len();
      state.send.push_back(header);
    }
    Arc::new(Self {
      state: Mutex::new(state),
      driver,
    })
  }

  pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }
}

impl State {
  /// Queues received bytes for the reader.
  pub(crate) fn received(&mut self, data: Bytes) {
    self.recv_len += data.len();
    self.recv.push_back(data);
    self.wake_reader();
  }

  pub(crate) fn wake_reader(&mut self) {
    if let Some(waker) = self.reader.take() {
      waker.wake();
    }
  }

  /// Chunks for the driver to write; QUIC advances a chunk it takes in part.
  pub(crate) fn sending(&mut self) -> &mut [Bytes] {
    self.send.make_contiguous()
  }

  /// QUIC took `bytes`, which end `chunks` whole chunks.
  pub(crate) fn sent(&mut self, chunks: usize, bytes: usize) {
    self.send.drain(..chunks);
    self.send_len -= bytes;
    self.wake_writer();
  }

  pub(crate) fn wake_writer(&mut self) {
    if let Some(waker) = self.writer.take() {
      waker.wake();
    }
  }

  /// The connection is gone: every waiting handle wakes to an error.
  pub(crate) fn close(&mut self) {
    self.gone = true;
    self.wake_reader();
    self.wake_writer();
  }
}

/// A bidirectional WebTransport stream; [`split`](Self::split) it to read and write from
/// separate tasks. Shutting down the write side finishes the stream.
pub struct BidiStream {
  send: SendStream,
  recv: RecvStream,
}

/// The sending side of a WebTransport stream (`AsyncWrite`); dropping it finishes the stream.
pub struct SendStream(Arc<Shared>);

/// The receiving side of a WebTransport stream (`AsyncRead`).
pub struct RecvStream(Arc<Shared>);

impl BidiStream {
  pub(crate) fn new(shared: &Arc<Shared>) -> Self {
    Self {
      send: SendStream(Arc::clone(shared)),
      recv: RecvStream(Arc::clone(shared)),
    }
  }

  /// Splits the stream into its sending and receiving sides.
  pub fn split(self) -> (SendStream, RecvStream) {
    (self.send, self.recv)
  }
}

impl SendStream {
  pub(crate) fn new(shared: &Arc<Shared>) -> Self {
    Self(Arc::clone(shared))
  }

  fn poll_write(&self, cx: &Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
    let mut state = self.0.lock();
    if let Some(code) = state.stopped {
      return Poll::Ready(Err(io::Error::new(
        io::ErrorKind::ConnectionReset,
        format!("stream stopped by peer with code {code}"),
      )));
    }
    if state.gone || state.finish {
      return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
    }
    if buf.is_empty() {
      return Poll::Ready(Ok(0));
    }
    let room = WINDOW.saturating_sub(state.send_len);
    if room == 0 {
      state.writer = Some(cx.waker().clone());
      return Poll::Pending;
    }
    let len = buf.len().min(room);
    let idle = state.send.is_empty();
    state.send.push_back(Bytes::copy_from_slice(&buf[..len]));
    state.send_len += len;
    drop(state);
    if idle {
      self.0.driver.wake_by_ref();
    }
    Poll::Ready(Ok(len))
  }

  fn poll_shutdown(&self) -> Poll<io::Result<()>> {
    let mut state = self.0.lock();
    if !state.finish {
      state.finish = true;
      drop(state);
      self.0.driver.wake_by_ref();
    }
    Poll::Ready(Ok(()))
  }
}

impl Drop for SendStream {
  fn drop(&mut self) {
    self.0.lock().writer_gone = true;
    self.0.driver.wake_by_ref();
  }
}

impl RecvStream {
  pub(crate) fn new(shared: &Arc<Shared>) -> Self {
    Self(Arc::clone(shared))
  }

  fn poll_read(&self, cx: &Context<'_>, out: &mut [u8]) -> Poll<io::Result<usize>> {
    let mut state = self.0.lock();
    let mut read = 0;
    while read < out.len()
      && let Some(chunk) = state.recv.front_mut()
    {
      let n = chunk.len().min(out.len() - read);
      out[read..read + n].copy_from_slice(&chunk[..n]);
      chunk.advance(n);
      if chunk.is_empty() {
        state.recv.pop_front();
      }
      read += n;
    }
    if read > 0 {
      state.recv_len -= read;
      // The driver waits for half a window to be read before it reads on.
      if state.recv_blocked && state.recv_len <= WINDOW / 2 {
        state.recv_blocked = false;
        drop(state);
        self.0.driver.wake_by_ref();
      }
      return Poll::Ready(Ok(read));
    }
    if state.fin || out.is_empty() {
      return Poll::Ready(Ok(0));
    }
    if let Some(code) = state.reset {
      return Poll::Ready(Err(io::Error::new(
        io::ErrorKind::ConnectionReset,
        format!("stream reset by peer with code {code}"),
      )));
    }
    if state.gone {
      return Poll::Ready(Err(io::ErrorKind::ConnectionAborted.into()));
    }
    state.reader = Some(cx.waker().clone());
    Poll::Pending
  }
}

impl Drop for RecvStream {
  fn drop(&mut self) {
    self.0.lock().reader_gone = true;
    self.0.driver.wake_by_ref();
  }
}

fn read_buf(stream: &RecvStream, cx: &Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
  let filled = std::task::ready!(stream.poll_read(cx, buf.initialize_unfilled()))?;
  buf.advance(filled);
  Poll::Ready(Ok(()))
}

macro_rules! impl_read {
  ($ty:ty, $recv:ident) => {
    impl tokio::io::AsyncRead for $ty {
      fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
      ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        read_buf(this.$recv(), cx, buf)
      }
    }

    impl futures_util::io::AsyncRead for $ty {
      fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
      ) -> Poll<io::Result<usize>> {
        self.get_mut().$recv().poll_read(cx, buf)
      }
    }
  };
}

macro_rules! impl_write {
  ($ty:ty, $send:ident) => {
    impl tokio::io::AsyncWrite for $ty {
      fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
      ) -> Poll<io::Result<usize>> {
        self.get_mut().$send().poll_write(cx, buf)
      }

      fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
      }

      fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().$send().poll_shutdown()
      }
    }

    impl futures_util::io::AsyncWrite for $ty {
      fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
      ) -> Poll<io::Result<usize>> {
        self.get_mut().$send().poll_write(cx, buf)
      }

      fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
      }

      fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().$send().poll_shutdown()
      }
    }
  };
}

impl BidiStream {
  fn recv_half(&self) -> &RecvStream {
    &self.recv
  }

  fn send_half(&self) -> &SendStream {
    &self.send
  }
}

impl RecvStream {
  fn recv_half(&self) -> &Self {
    self
  }
}

impl SendStream {
  fn send_half(&self) -> &Self {
    self
  }
}

impl_read!(BidiStream, recv_half);
impl_read!(RecvStream, recv_half);
impl_write!(BidiStream, send_half);
impl_write!(SendStream, send_half);
