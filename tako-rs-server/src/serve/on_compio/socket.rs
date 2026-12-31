//! A compio socket behind the Tokio I/O traits that TLS and the HTTP drivers use.

use std::future::Future;
use std::io;
use std::io::IoSlice;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use compio::BufResult;
use compio::io::AsyncRead;
use send_wrapper::SendWrapper;
use tokio::io::ReadBuf;

use super::Stream;
use crate::serve::Connection;
use crate::serve::ResetOnDrop;

#[cfg(unix)]
mod direct;
mod queued;

/// The kernel owns the buffer of a read in flight, so a waiting connection keeps this much.
const READ: usize = 8 << 10;
/// The most one read takes after one that filled its buffer.
const LARGEST_READ: usize = 64 << 10;

/// An operation in flight, which has the half of the socket it runs on and its buffer.
type Operation<H, T> = Pin<Box<dyn Future<Output = (H, io::Result<T>, Vec<u8>)>>>;

pub(super) struct Socket<S: Stream>(SendWrapper<Halves<S>>);

struct Halves<S: Stream> {
  reader: Reader<S::ReadHalf>,
  #[cfg(unix)]
  writer: direct::Writer<S::WriteHalf>,
  #[cfg(not(unix))]
  writer: queued::Writer<S::WriteHalf>,
}

impl<S: Stream> Socket<S> {
  pub(super) fn new(stream: S) -> io::Result<Self> {
    let (read, write) = stream.split();
    Ok(Self(SendWrapper::new(Halves {
      reader: Reader {
        half: Some(read),
        reading: None,
        buf: Vec::new(),
        taken: 0,
        filled: false,
      },
      #[cfg(unix)]
      writer: direct::Writer::new(write)?,
      #[cfg(not(unix))]
      writer: queued::Writer::new(write),
    })))
  }
}

impl<S: Stream> ResetOnDrop for Socket<S> {
  fn reset_on_drop(&self) {
    self.0.writer.reset_on_drop();
  }
}

impl<S: Stream> Connection for Socket<S> {}

struct Reader<R> {
  half: Option<R>,
  reading: Option<Operation<R, usize>>,
  buf: Vec<u8>,
  taken: usize,
  /// The last read filled its buffer, so more is probably there.
  filled: bool,
}

impl<R: AsyncRead + 'static> Reader<R> {
  fn poll_read(&mut self, cx: &mut Context<'_>, out: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
    if self.taken == self.buf.len() {
      if let Some(mut half) = self.half.take() {
        let mut buf = std::mem::take(&mut self.buf);
        self.taken = 0;
        let size = if self.filled {
          out.remaining().clamp(READ, LARGEST_READ)
        } else {
          READ
        };
        if buf.capacity() == size {
          buf.clear();
        } else {
          buf = Vec::with_capacity(size);
        }
        self.reading = Some(Box::pin(async move {
          let BufResult(read, buf) = half.read(buf).await;
          (half, read, buf)
        }));
      }
      if let Some(reading) = &mut self.reading {
        let (half, read, buf) = ready!(reading.as_mut().poll(cx));
        self.reading = None;
        self.half = Some(half);
        self.filled = buf.len() == buf.capacity();
        self.buf = buf;
        read?;
      }
    }
    let ready = &self.buf[self.taken..];
    let count = ready.len().min(out.remaining());
    out.put_slice(&ready[..count]);
    self.taken += count;
    Poll::Ready(Ok(()))
  }
}

impl<S: Stream> tokio::io::AsyncRead for Socket<S> {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    self.get_mut().0.reader.poll_read(cx, buf)
  }
}

impl<S: Stream> tokio::io::AsyncWrite for Socket<S> {
  fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
    self.poll_write_vectored(cx, &[IoSlice::new(buf)])
  }

  fn poll_write_vectored(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    self.get_mut().0.writer.poll_write(cx, bufs)
  }

  fn is_write_vectored(&self) -> bool {
    true
  }

  fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.get_mut().0.writer.poll_flush(cx)
  }

  fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.get_mut().0.writer.poll_shutdown(cx)
  }
}
