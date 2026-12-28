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
    if version == Version::Http11 && code == 200 && reason == "OK" {
      out.put_slice(b"HTTP/1.1 200 OK\r\n");
      return Self { out };
    }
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
    // The whole buffer goes out and is cut back after: a copy of fixed size is a few stores.
    let mut line = *b"content-length: 00000000000000000000\r\n";
    let digits = len.checked_ilog10().unwrap_or(0) as usize + 1;
    let end = 16 + digits;
    let mut rest = len;
    for at in (16..end).rev() {
      line[at] = b'0' + (rest % 10) as u8;
      rest /= 10;
    }
    line[end..end + 2].copy_from_slice(b"\r\n");
    let start = self.out.len();
    self.out.put_slice(&line);
    self.out.truncate(start + end + 2);
  }

  /// Writes the `date` field; an IMF-fixdate is always 29 bytes long.
  pub fn date(&mut self, value: &[u8; 29]) {
    let mut line = *b"date: Thu, 01 Jan 1970 00:00:00 GMT\r\n";
    line[6..35].copy_from_slice(value);
    self.out.put_slice(&line);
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
  let len = name.len() + value.len() + 4;
  out.reserve(len);
  // SAFETY: `len` bytes past the end are reserved, and the four parts fill exactly those.
  unsafe {
    // `as_mut_ptr` would only cover the bytes that are already written.
    let at = out.spare_capacity_mut().as_mut_ptr().cast::<u8>();
    copy_short(name, at);
    let at = at.add(name.len());
    at.cast::<[u8; 2]>().write_unaligned(*b": ");
    copy_short(value, at.add(2));
    let at = at.add(2 + value.len());
    at.cast::<[u8; 2]>().write_unaligned(*b"\r\n");
    out.set_len(out.len() + len);
  }
}

/// Copies `src` in overlapping steps of fixed size, which spares a short field the call to
/// `memcpy`.
///
/// # Safety
///
/// `dst` must be valid for writes of `src.len()` bytes that do not overlap `src`.
#[inline]
unsafe fn copy_short(src: &[u8], dst: *mut u8) {
  let (from, len) = (src.as_ptr(), src.len());
  // SAFETY: every step stays within the `len` bytes both sides are valid for.
  unsafe {
    match len {
      0..4 => {
        for at in 0..len {
          *dst.add(at) = *from.add(at);
        }
      }
      4..8 => copy_ends::<4>(from, dst, len),
      8..16 => copy_ends::<8>(from, dst, len),
      16..33 => copy_ends::<16>(from, dst, len),
      33..65 => copy_ends::<32>(from, dst, len),
      _ => std::ptr::copy_nonoverlapping(from, dst, len),
    }
  }
}

/// Copies the first and the last `N` of `len` bytes, which is all of them up to `2 * N`.
///
/// # Safety
///
/// `len` must be at least `N`, and both pointers valid for `len` bytes that do not overlap.
#[inline]
unsafe fn copy_ends<const N: usize>(from: *const u8, dst: *mut u8, len: usize) {
  // SAFETY: both blocks lie within the `len` bytes.
  unsafe {
    let head = from.cast::<[u8; N]>().read_unaligned();
    let tail = from.add(len - N).cast::<[u8; N]>().read_unaligned();
    dst.cast::<[u8; N]>().write_unaligned(head);
    dst.add(len - N).cast::<[u8; N]>().write_unaligned(tail);
  }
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
