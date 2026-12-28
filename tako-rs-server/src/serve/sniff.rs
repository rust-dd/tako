//! Tells HTTP/2 with prior knowledge from HTTP/1.1 by the connection's first bytes.

use std::io;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;

use super::Wire;

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Reads until the bytes leave the HTTP/2 preface or complete it, and returns them for replay.
/// One read usually holds a whole HTTP/1.1 request, so this costs no extra syscall.
pub(crate) async fn sniff<S: AsyncRead + Unpin>(io: &mut S) -> io::Result<(Wire, Bytes)> {
  let mut read = BytesMut::with_capacity(4096);
  loop {
    if io.read_buf(&mut read).await? == 0 {
      return Ok((Wire::Http1, read.freeze()));
    }
    let seen = read.len().min(PREFACE.len());
    if read[..seen] != PREFACE[..seen] {
      return Ok((Wire::Http1, read.freeze()));
    }
    if seen == PREFACE.len() {
      return Ok((Wire::H2, read.freeze()));
    }
  }
}

pin_project_lite::pin_project! {
  /// A connection whose first bytes were already read; they are read again first.
  pub(crate) struct Prefixed<S> {
    prefix: Bytes,
    #[pin]
    io: S,
  }
}

impl<S> Prefixed<S> {
  pub(crate) fn new(prefix: Bytes, io: S) -> Self {
    Self { prefix, io }
  }

  pub(crate) fn get_ref(&self) -> &S {
    &self.io
  }
}

impl<S: super::ResetOnDrop> super::ResetOnDrop for Prefixed<S> {
  fn reset_on_drop(&self) {
    self.io.reset_on_drop();
  }
}

impl<S: AsyncRead> AsyncRead for Prefixed<S> {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    let this = self.project();
    if this.prefix.is_empty() {
      return this.io.poll_read(cx, buf);
    }
    let n = this.prefix.len().min(buf.remaining());
    buf.put_slice(&this.prefix[..n]);
    this.prefix.advance(n);
    Poll::Ready(Ok(()))
  }
}

impl<S: AsyncWrite> AsyncWrite for Prefixed<S> {
  fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
    self.project().io.poll_write(cx, buf)
  }

  fn poll_write_vectored(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[io::IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    self.project().io.poll_write_vectored(cx, bufs)
  }

  fn is_write_vectored(&self) -> bool {
    self.io.is_write_vectored()
  }

  fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.project().io.poll_flush(cx)
  }

  fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.project().io.poll_shutdown(cx)
  }
}
