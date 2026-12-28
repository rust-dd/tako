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
use compio::io::AsyncWrite;
use compio::io::AsyncWriteExt;
use compio::io::util::Splittable;
use send_wrapper::SendWrapper;
use tokio::io::ReadBuf;

/// The kernel owns the buffer of a read in flight, so a waiting connection keeps this much.
const READ: usize = 8 << 10;
/// The most one read takes after one that filled its buffer.
const LARGEST_READ: usize = 64 << 10;
/// Bytes copied ahead of the socket, 64 KiB of a body and its head. The rest stays with the HTTP
/// driver, whose limits are what stops a client that does not read.
const WRITE: usize = 72 << 10;

/// An operation in flight, which has the half of the socket it runs on and its buffer.
type Operation<H, T> = Pin<Box<dyn Future<Output = (H, io::Result<T>, Vec<u8>)>>>;

pub(super) struct Socket<S: Splittable>(SendWrapper<Halves<S::ReadHalf, S::WriteHalf>>);

struct Halves<R, W> {
  reader: Reader<R>,
  writer: Writer<W>,
}

impl<S: Splittable> Socket<S> {
  pub(super) fn new(stream: S) -> Self {
    let (read, write) = stream.split();
    Self(SendWrapper::new(Halves {
      reader: Reader {
        half: Some(read),
        reading: None,
        buf: Vec::new(),
        taken: 0,
        filled: false,
      },
      writer: Writer {
        half: Some(write),
        writing: None,
        buf: Vec::new(),
        shut: false,
      },
    }))
  }
}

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

struct Writer<W> {
  half: Option<W>,
  writing: Option<Operation<W, ()>>,
  buf: Vec<u8>,
  shut: bool,
}

impl<W: AsyncWrite + 'static> Writer<W> {
  /// Waits for the operation in flight, which empties the buffer.
  fn poll_settle(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    let Some(writing) = &mut self.writing else {
      return Poll::Ready(Ok(()));
    };
    let (half, result, buf) = ready!(writing.as_mut().poll(cx));
    self.writing = None;
    self.half = Some(half);
    self.buf = buf;
    self.buf.clear();
    Poll::Ready(result)
  }

  fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    if let Some(mut half) = self.half.take() {
      let buf = std::mem::take(&mut self.buf);
      self.writing = Some(Box::pin(async move {
        let BufResult(result, buf) = half.write_all(buf).await;
        (half, result, buf)
      }));
    }
    self.poll_settle(cx)
  }

  fn poll_write(&mut self, cx: &mut Context<'_>, parts: &[IoSlice<'_>]) -> Poll<io::Result<usize>> {
    ready!(self.poll_settle(cx))?;
    if self.buf.len() == WRITE {
      ready!(self.poll_send(cx))?;
    }
    let size = self.buf.len() + parts.iter().map(|part| part.len()).sum::<usize>();
    if size > self.buf.capacity() {
      // Left to itself the buffer would double past the limit.
      let capacity = size.max(2 * self.buf.capacity()).min(WRITE);
      self.buf.reserve_exact(capacity - self.buf.len());
    }
    let mut taken = 0;
    for part in parts {
      let count = part.len().min(WRITE - self.buf.len());
      self.buf.extend_from_slice(&part[..count]);
      taken += count;
    }
    Poll::Ready(Ok(taken))
  }

  fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    ready!(self.poll_settle(cx))?;
    if !self.buf.is_empty() {
      ready!(self.poll_send(cx))?;
    }
    // A large response must not leave its buffer to a connection that then waits.
    if self.buf.capacity() > READ {
      self.buf = Vec::new();
    }
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    ready!(self.poll_flush(cx))?;
    if !self.shut
      && let Some(mut half) = self.half.take()
    {
      self.shut = true;
      self.writing = Some(Box::pin(async move {
        let result = half.shutdown().await;
        (half, result, Vec::new())
      }));
    }
    self.poll_settle(cx)
  }
}

impl<S: Splittable> tokio::io::AsyncRead for Socket<S>
where
  S::ReadHalf: AsyncRead + Unpin + 'static,
  S::WriteHalf: Unpin,
{
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    self.get_mut().0.reader.poll_read(cx, buf)
  }
}

impl<S: Splittable> tokio::io::AsyncWrite for Socket<S>
where
  S::ReadHalf: Unpin,
  S::WriteHalf: AsyncWrite + Unpin + 'static,
{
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
