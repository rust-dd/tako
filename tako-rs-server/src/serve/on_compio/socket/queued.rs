//! Sends through operations, which own the bytes they send.

use std::io;
use std::io::IoSlice;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use compio::BufResult;
use compio::io::AsyncWrite;
use compio::io::AsyncWriteExt;

use super::Operation;

/// Bytes copied ahead of the socket, 64 KiB of a body and its head. The rest stays with the HTTP
/// driver, whose limits are what stops a client that does not read.
const WRITE: usize = 72 << 10;
/// A buffer up to this size is kept between responses.
const KEPT: usize = 8 << 10;

pub(super) struct Writer<W> {
  half: Option<W>,
  writing: Option<Operation<W, ()>>,
  buf: Vec<u8>,
  shut: bool,
}

#[cfg(not(unix))]
impl<W: compio::driver::ToSharedFd<socket2::Socket>> Writer<W> {
  pub(super) fn reset_on_drop(&self) {
    // An operation in flight keeps the half, and its socket closes as usual.
    if let Some(half) = &self.half {
      crate::serve::close_with_reset(socket2::SockRef::from(&*half.to_shared_fd()));
    }
  }
}

impl<W: AsyncWrite + 'static> Writer<W> {
  pub(super) fn new(half: W) -> Self {
    Self {
      half: Some(half),
      writing: None,
      buf: Vec::new(),
      shut: false,
    }
  }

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

  pub(super) fn poll_write(
    &mut self,
    cx: &mut Context<'_>,
    parts: &[IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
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

  pub(super) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    ready!(self.poll_settle(cx))?;
    if !self.buf.is_empty() {
      ready!(self.poll_send(cx))?;
    }
    // A large response must not leave its buffer to a connection that then waits.
    if self.buf.capacity() > KEPT {
      self.buf = Vec::new();
    }
    Poll::Ready(Ok(()))
  }

  pub(super) fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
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
