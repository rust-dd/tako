use std::io;
use std::task::Context;
use std::task::Poll;

use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use http::HeaderMap;
use tako_rs_proto::h1::BodyEncoder;
use tokio::io::AsyncWrite;

use super::super::wire::Writer;

/// Body pieces up to this size are copied next to the head instead of written on their own.
const COPY_LIMIT: usize = 2048;

/// Response bytes on their way to the socket: small pieces are gathered into one buffer,
/// large ones are queued as they are.
pub(super) struct Output {
  buf: BytesMut,
  writer: Writer,
}

impl Output {
  pub(super) fn new() -> Self {
    Self {
      buf: BytesMut::with_capacity(8 << 10),
      writer: Writer::default(),
    }
  }

  /// Where the next head or framing goes.
  pub(super) fn buf(&mut self) -> &mut BytesMut {
    if self.buf.capacity() - self.buf.len() < 1024 {
      self.buf.reserve(4096);
    }
    &mut self.buf
  }

  /// Bytes not yet taken by the socket.
  pub(super) fn backlog(&self) -> usize {
    self.writer.backlog() + self.buf.len()
  }

  pub(super) fn is_idle(&self) -> bool {
    self.buf.is_empty() && self.writer.is_idle()
  }

  /// Writes one piece of body; `false` when it ran past the declared length.
  pub(super) fn body(&mut self, encoder: &mut BodyEncoder, data: Bytes) -> bool {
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
    self.flush();
    self.writer.poll_write(io, cx)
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
