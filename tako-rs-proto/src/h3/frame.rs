//! HTTP/3 frames (RFC 9114, section 7): an incremental reader for frames split across input
//! chunks, and the frame heads this side writes.

use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;

use super::varint;

pub const DATA: u64 = 0x0;
pub const HEADERS: u64 = 0x1;
pub const CANCEL_PUSH: u64 = 0x3;
pub const SETTINGS: u64 = 0x4;
pub const PUSH_PROMISE: u64 = 0x5;
pub const GOAWAY: u64 = 0x7;
pub const MAX_PUSH_ID: u64 = 0xd;
/// Not a frame: it opens a WebTransport bidirectional stream and is followed by the session ID
/// instead of a length (draft-ietf-webtrans-http3).
pub const WEBTRANSPORT_STREAM: u64 = 0x41;

/// A type of the form 0x1f * N + 0x21, reserved to exercise the rule that unknown types are
/// ignored (section 7.2.8); the same space is reserved for settings, stream types and codes.
#[must_use]
pub const fn is_reserved(value: u64) -> bool {
  value >= 0x21 && (value - 0x21).is_multiple_of(0x1f)
}

/// HTTP/2 frame types with no HTTP/3 counterpart; receiving one is `H3_FRAME_UNEXPECTED`.
#[must_use]
pub const fn is_http2_only(ty: u64) -> bool {
  matches!(ty, 0x2 | 0x6 | 0x8 | 0x9)
}

/// What [`FrameReader::poll`] read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
  /// A frame starts. Its payload is skipped unless [`FrameReader::stream`] or
  /// [`FrameReader::buffer`] is called before the next poll.
  Head { ty: u64, len: u64 },
  /// The next part of a streamed payload, a slice of the input.
  Data(Bytes),
  /// A whole buffered payload of a frame of type `ty`.
  Payload { ty: u64, payload: Bytes },
}

#[derive(Debug, Default)]
enum Mode {
  #[default]
  Type,
  /// The type is read, the length is next.
  Length(u64),
  Skip(u64),
  Stream(u64),
  Buffer(usize, BytesMut),
}

/// Splits one stream's bytes into frames. A payload is skipped, handed out piece by piece as it
/// arrives, or collected whole, as the caller chooses at its head.
#[derive(Debug, Default)]
pub struct FrameReader {
  mode: Mode,
  partial: varint::Partial,
  ty: u64,
}

impl FrameReader {
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// Reads the next piece off `input`; `None` once `input` is used up. Bytes of a frame head or
  /// buffered payload that arrive split are kept until the rest comes.
  pub fn poll(&mut self, input: &mut Bytes) -> Option<Piece> {
    loop {
      match &mut self.mode {
        Mode::Type => {
          self.ty = self.partial.read(input)?;
          self.mode = Mode::Length(self.ty);
        }
        Mode::Length(ty) => {
          let ty = *ty;
          let len = self.partial.read(input)?;
          self.mode = Mode::Skip(len);
          return Some(Piece::Head { ty, len });
        }
        Mode::Skip(0) | Mode::Stream(0) => self.mode = Mode::Type,
        Mode::Skip(rest) => {
          if input.is_empty() {
            return None;
          }
          let n = input
            .len()
            .min(usize::try_from(*rest).unwrap_or(usize::MAX));
          input.advance(n);
          *rest -= n as u64;
        }
        Mode::Stream(rest) => {
          if input.is_empty() {
            return None;
          }
          let n = input
            .len()
            .min(usize::try_from(*rest).unwrap_or(usize::MAX));
          *rest -= n as u64;
          return Some(Piece::Data(input.split_to(n)));
        }
        Mode::Buffer(len, buf) => {
          let payload = if buf.is_empty() && input.len() >= *len {
            input.split_to(*len)
          } else {
            let n = input.len().min(*len - buf.len());
            buf.extend_from_slice(&input[..n]);
            input.advance(n);
            if buf.len() < *len {
              return None;
            }
            std::mem::take(buf).freeze()
          };
          self.mode = Mode::Type;
          return Some(Piece::Payload {
            ty: self.ty,
            payload,
          });
        }
      }
    }
  }

  /// Hands out the payload of the frame whose head was just read as [`Piece::Data`].
  pub fn stream(&mut self) {
    if let Mode::Skip(len) = self.mode {
      self.mode = Mode::Stream(len);
    }
  }

  /// Collects the payload of the frame whose head was just read into one [`Piece::Payload`];
  /// the caller bounds its length first.
  pub fn buffer(&mut self) {
    if let Mode::Skip(len) = self.mode {
      self.mode = Mode::Buffer(len as usize, BytesMut::new());
    }
  }

  /// No frame is partly read, so the stream may end here (section 7.1).
  #[must_use]
  pub fn is_idle(&self) -> bool {
    matches!(self.mode, Mode::Type | Mode::Skip(0) | Mode::Stream(0)) && !self.partial.is_partial()
  }
}

/// Appends a frame head; `len` payload bytes must follow.
pub fn head(ty: u64, len: u64, out: &mut impl BufMut) {
  varint::encode(ty, out);
  varint::encode(len, out);
}

/// Appends the head of a DATA frame, so a body chunk can follow it without being copied.
pub fn data_head(len: usize, out: &mut impl BufMut) {
  head(DATA, len as u64, out);
}

/// Appends a DATA frame that [`extend_data`] can add to and returns where its payload starts.
/// Its length takes two bytes, whatever it is, and so must stay below 16 KiB.
pub fn open_data(payload: &[u8], out: &mut BytesMut) -> usize {
  out.put_slice(&[DATA as u8, 0, 0]);
  let start = out.len();
  extend_data(start, payload, out);
  start
}

/// Adds to the DATA frame at the end of `out` whose payload starts at `start`.
pub fn extend_data(start: usize, payload: &[u8], out: &mut BytesMut) {
  out.extend_from_slice(payload);
  let len = out.len() - start;
  debug_assert!(len < 1 << 14, "too long for its head: {len}");
  out[start - 2..start].copy_from_slice(&(0x4000 | len as u16).to_be_bytes());
}

/// Appends a GOAWAY frame carrying `id`.
pub fn goaway(id: u64, out: &mut impl BufMut) {
  head(GOAWAY, varint::size(id) as u64, out);
  varint::encode(id, out);
}

/// Appends a HEADERS frame whose field section `encode` writes, patching in its length after.
pub(crate) fn headers(out: &mut BytesMut, encode: impl FnOnce(&mut BytesMut)) {
  varint::encode(HEADERS, out);
  let at = out.len();
  out.put_u8(0);
  encode(out);
  let len = out.len() - at - 1;
  let size = varint::size(len as u64);
  if size > 1 {
    out.put_bytes(0, size - 1);
    out.copy_within(at + 1..at + 1 + len, at + size);
  }
  let mut slot = &mut out[at..at + size];
  varint::encode(len as u64, &mut slot);
}
