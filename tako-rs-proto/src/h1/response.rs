use bytes::BufMut;
use bytes::BytesMut;

use super::Version;

/// Writes `HTTP/1.x <code> <reason>\r\n`.
pub fn status_line(out: &mut BytesMut, version: Version, code: u16, reason: &str) {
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
}

/// Writes one `name: value\r\n` field line.
pub fn field(out: &mut BytesMut, name: &[u8], value: &[u8]) {
  out.reserve(name.len() + value.len() + 4);
  out.put_slice(name);
  out.put_slice(b": ");
  out.put_slice(value);
  out.put_slice(b"\r\n");
}

/// Ends the head: the empty line before the body.
pub fn end_head(out: &mut BytesMut) {
  out.put_slice(b"\r\n");
}

/// Writes a chunk-size line; the chunk's data and then `\r\n` follow it.
pub fn chunk_head(out: &mut BytesMut, len: usize) {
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

/// Ends a chunked body: the last chunk, then trailer fields, then the empty line.
pub fn last_chunk<'a>(
  out: &mut BytesMut,
  trailers: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
) {
  out.put_slice(b"0\r\n");
  for (name, value) in trailers {
    field(out, name, value);
  }
  out.put_slice(b"\r\n");
}
