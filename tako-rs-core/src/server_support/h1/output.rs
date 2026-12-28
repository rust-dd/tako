use std::io;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use http::HeaderMap;
use tako_rs_proto::h1::BodyEncoder;
use tokio::io::AsyncWrite;

use super::super::buffers;
use super::super::wire::Writer;
use super::batch::Held;

/// Body pieces up to this size are copied next to the head instead of written on their own.
const COPY_LIMIT: usize = 2048;

/// Response bytes on their way to the socket: small pieces are gathered into one buffer,
/// large ones are queued as they are.
pub(super) struct Output {
  buf: BytesMut,
  writer: Writer,
  /// Bytes went out of `buf` itself since the socket was last flushed.
  unflushed: bool,
  held: Held,
}

impl Output {
  pub(super) fn new() -> Self {
    Self {
      buf: BytesMut::new(),
      writer: Writer::default(),
      unflushed: false,
      held: Held::default(),
    }
  }

  /// Where the next head or framing goes.
  pub(super) fn buf(&mut self) -> &mut BytesMut {
    if self.buf.capacity() == 0 {
      self.buf = buffers::take();
    } else if self.buf.capacity() - self.buf.len() < 1024 {
      buffers::reserve(&mut self.buf, 4096);
    }
    &mut self.buf
  }

  /// Before the connection waits: gives the buffer back once everything in it has been written,
  /// even while queued body chunks still wait for the socket.
  pub(super) fn release(&mut self) {
    self.held.set(self.backlog());
    if self.buf.is_empty() {
      buffers::give_back(&mut self.buf);
    }
  }

  /// Bytes not yet taken by the socket.
  pub(super) fn backlog(&self) -> usize {
    self.writer.backlog() + self.buf.len()
  }

  /// Enough is ready to be written before the next pipelined request is answered.
  pub(super) fn is_batch(&self) -> bool {
    self.backlog() >= Held::batch()
  }

  pub(super) fn is_idle(&self) -> bool {
    self.buf.is_empty() && !self.unflushed && self.writer.is_idle()
  }

  /// Writes one piece of body; `false` when it ran past the declared length.
  pub(super) fn body(&mut self, encoder: &mut BodyEncoder, data: Bytes) -> bool {
    // A large piece is queued as it is, so it needs no pooled buffer.
    if self.buf.capacity() == 0 && data.len() <= COPY_LIMIT {
      self.buf = buffers::take();
    }
    let piece = encoder.encode(&mut self.buf, data);
    self.emit(piece.data);
    self.buf.put_slice(piece.suffix);
    piece.fits
  }

  /// [`body`](Self::body) for bytes the response owns, copied unless they are large.
  pub(super) fn body_owned(&mut self, encoder: &mut BodyEncoder, data: Vec<u8>) -> bool {
    if data.len() > COPY_LIMIT {
      return self.body(encoder, Bytes::from(data));
    }
    encoder.encode_slice(&mut self.buf, &data)
  }

  /// Ends the body; `false` when it fell short of the declared length.
  pub(super) fn end_body(&mut self, encoder: BodyEncoder, trailers: Option<&HeaderMap>) -> bool {
    let fields = trailers
      .into_iter()
      .flatten()
      .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()));
    encoder.finish(&mut self.buf, fields)
  }

  pub(super) fn poll_write<S: AsyncWrite + Unpin>(
    &mut self,
    io: &mut S,
    cx: &mut Context<'_>,
  ) -> Poll<io::Result<bool>> {
    if !self.writer.is_idle() {
      self.flush();
      return self.writer.poll_write(io, cx);
    }
    // With nothing queued the buffer goes out in place: splitting it off would share it, and
    // every later response would pay for the reference count.
    let mut wrote = false;
    while !self.buf.is_empty() {
      let written = match Pin::new(&mut *io).poll_write(cx, &self.buf) {
        Poll::Ready(result) => result?,
        Poll::Pending if wrote => return Poll::Ready(Ok(true)),
        Poll::Pending => return Poll::Pending,
      };
      if written == 0 {
        return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
      }
      self.buf.advance(written);
      wrote = true;
      self.unflushed = true;
    }
    if self.unflushed {
      ready!(Pin::new(io).poll_flush(cx))?;
      self.unflushed = false;
    }
    Poll::Ready(Ok(wrote))
  }

  fn emit(&mut self, data: Bytes) {
    if data.len() <= COPY_LIMIT {
      self.buf.put_slice(&data);
    } else {
      self.flush();
      self.writer.push(data);
    }
  }

  fn flush(&mut self) {
    if !self.buf.is_empty() {
      self.writer.push(self.buf.split().freeze());
    }
  }
}
