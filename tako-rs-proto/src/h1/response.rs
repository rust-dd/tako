use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;

use super::Version;

/// A response head being written: the status line first, then fields, then the empty line
/// that [`ResponseHead::finish`] adds.
#[must_use = "the head is incomplete until `finish`"]
pub struct ResponseHead<'a> {
  out: &'a mut BytesMut,
}

impl<'a> ResponseHead<'a> {
  /// Starts the head with `HTTP/1.x <code> <reason>\r\n`.
  pub fn new(out: &'a mut BytesMut, version: Version, code: u16, reason: &str) -> Self {
    out.put_slice(match version {
      Version::Http10 => b"HTTP/1.0 ",
      Version::Http11 => b"HTTP/1.1 ",
    });
    out.put_slice(&[
      b'0' + (code / 100 % 10) as u8,
      b'0' + (code / 10 % 10) as u8,
      b'0' + (code % 10) as u8,
      b' ',
    ]);
    out.put_slice(reason.as_bytes());
    out.put_slice(b"\r\n");
    Self { out }
  }

  /// Writes one `name: value\r\n` field line.
  pub fn field(&mut self, name: &[u8], value: &[u8]) {
    field_line(self.out, name, value);
  }

  pub fn content_length(&mut self, len: u64) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    let mut rest = len;
    loop {
      at -= 1;
      digits[at] = b'0' + (rest % 10) as u8;
      rest /= 10;
      if rest == 0 {
        break;
      }
    }
    self.field(b"content-length", &digits[at..]);
  }

  pub fn finish(self) {
    self.out.put_slice(b"\r\n");
  }
}

/// Frames a response body (RFC 9112, sections 6 and 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyEncoder {
  /// Nothing follows the head: a HEAD request, or a status without content.
  None,
  /// The bytes still owed to a declared `content-length`.
  Length(u64),
  Chunked,
  /// Until the connection closes.
  Close,
}

/// One piece of body as it goes out: whatever [`BodyEncoder::encode`] wrote, then `data`,
/// then `suffix`.
#[derive(Debug)]
pub struct Piece {
  pub data: Bytes,
  pub suffix: &'static [u8],
  /// `false` when the piece ran past the declared length and was cut there.
  pub fits: bool,
}

impl BodyEncoder {
  /// Writes what goes before `data` into `out`.
  pub fn encode(&mut self, out: &mut BytesMut, mut data: Bytes) -> Piece {
    let (len, suffix, fits) = self.frame(out, data.len());
    data.truncate(len);
    Piece { data, suffix, fits }
  }

  /// Copies `data` with its framing into `out`; `false` when it ran past the declared length.
  pub fn encode_slice(&mut self, out: &mut BytesMut, data: &[u8]) -> bool {
    let (len, suffix, fits) = self.frame(out, data.len());
    out.put_slice(&data[..len]);
    out.put_slice(suffix);
    fits
  }

  /// Writes the prefix for `len` bytes; returns how many of them go out, the suffix, and
  /// whether they all fit.
  fn frame(&mut self, out: &mut BytesMut, len: usize) -> (usize, &'static [u8], bool) {
    match self {
      Self::None => (0, b"", true),
      Self::Length(left) if len as u64 > *left => {
        let fits = usize::try_from(*left).unwrap_or(usize::MAX);
        *left = 0;
        (fits, b"", false)
      }
      Self::Length(left) => {
        *left -= len as u64;
        (len, b"", true)
      }
      Self::Chunked if len == 0 => (0, b"", true),
      Self::Chunked => {
        chunk_size(out, len);
        (len, b"\r\n", true)
      }
      Self::Close => (len, b"", true),
    }
  }

  /// Ends the body; trailer fields go out only with chunked coding. `false` when the body fell
  /// short of the declared length.
  pub fn finish<'a>(
    self,
    out: &mut BytesMut,
    trailers: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
  ) -> bool {
    match self {
      Self::Chunked => {
        out.put_slice(b"0\r\n");
        for (name, value) in trailers {
          field_line(out, name, value);
        }
        out.put_slice(b"\r\n");
        true
      }
      Self::Length(left) => left == 0,
      Self::None | Self::Close => true,
    }
  }
}

fn field_line(out: &mut BytesMut, name: &[u8], value: &[u8]) {
  out.reserve(name.len() + value.len() + 4);
  out.put_slice(name);
  out.put_slice(b": ");
  out.put_slice(value);
  out.put_slice(b"\r\n");
}

fn chunk_size(out: &mut BytesMut, len: usize) {
  let mut digits = [0u8; 16];
  let mut at = digits.len();
  let mut rest = len;
  loop {
    at -= 1;
    digits[at] = b"0123456789abcdef"[rest & 0xf];
    rest >>= 4;
    if rest == 0 {
      break;
    }
  }
  out.put_slice(&digits[at..]);
  out.put_slice(b"\r\n");
}
