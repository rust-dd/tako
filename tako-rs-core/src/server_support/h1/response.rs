use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::header::CONNECTION;
use http::header::CONTENT_LENGTH;
use http::header::TRANSFER_ENCODING;
use tako_rs_proto::h1;

use super::super::wire::Writer;

/// Body pieces up to this size are copied next to the head instead of written on their own.
const COPY_LIMIT: usize = 2048;

/// How a response body goes on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Framing {
  /// Nothing follows the head: a HEAD request, or a status without content.
  None,
  /// The bytes still owed to a declared `content-length`.
  Length(u64),
  Chunked,
  /// Until the connection closes: an HTTP/1.0 client and a body of unknown length.
  Close,
}

/// What the request decided about its response.
pub(super) struct Exchange {
  pub version: h1::Version,
  pub head_request: bool,
  pub keep_alive: bool,
}

/// Writes the status line and fields; returns the body framing and whether the connection
/// stays open.
pub(super) fn head(
  out: &mut BytesMut,
  status: StatusCode,
  headers: &HeaderMap,
  exact: Option<u64>,
  exchange: &Exchange,
  date: Option<&HeaderValue>,
) -> (Framing, bool) {
  let code = status.as_u16();
  let bodiless = code < 200 || code == 204;
  let declared = headers.get(CONTENT_LENGTH).and_then(parse_length);
  let framing = if bodiless || code == 304 || exchange.head_request {
    Framing::None
  } else if let Some(len) = declared.or(exact) {
    Framing::Length(len)
  } else if exchange.version == h1::Version::Http11 {
    Framing::Chunked
  } else {
    Framing::Close
  };
  let connection = headers.get(CONNECTION);
  let keep_alive = exchange.keep_alive
    && framing != Framing::Close
    && !connection.is_some_and(|value| has_token(value.as_bytes(), b"close"));

  h1::status_line(
    out,
    exchange.version,
    code,
    status.canonical_reason().unwrap_or(""),
  );
  for (name, value) in headers {
    if name == TRANSFER_ENCODING || (bodiless && name == CONTENT_LENGTH) {
      continue;
    }
    h1::field(out, name.as_str().as_bytes(), value.as_bytes());
  }
  if declared.is_none() && !bodiless && code != 304 {
    match framing {
      Framing::Length(len) => content_length(out, len),
      Framing::Chunked => h1::field(out, b"transfer-encoding", b"chunked"),
      // A HEAD response names the length its GET would have had.
      Framing::None => {
        if let Some(len) = exact {
          content_length(out, len);
        }
      }
      Framing::Close => {}
    }
  }
  if let Some(date) = date {
    h1::field(out, b"date", date.as_bytes());
  }
  if connection.is_none() {
    match (exchange.version, keep_alive) {
      (h1::Version::Http11, false) => h1::field(out, b"connection", b"close"),
      (h1::Version::Http10, true) => h1::field(out, b"connection", b"keep-alive"),
      _ => {}
    }
  }
  h1::end_head(out);
  (framing, keep_alive)
}

/// Writes one piece of body; `false` when it ran past the declared length.
pub(super) fn data(
  out: &mut BytesMut,
  writer: &mut Writer,
  framing: &mut Framing,
  data: Bytes,
) -> bool {
  match framing {
    Framing::None => true,
    Framing::Length(left) => {
      let len = data.len() as u64;
      if len > *left {
        let fits = usize::try_from(*left).unwrap_or(usize::MAX);
        emit(out, writer, data.slice(..fits));
        *left = 0;
        return false;
      }
      *left -= len;
      emit(out, writer, data);
      true
    }
    Framing::Chunked => {
      if !data.is_empty() {
        h1::chunk_head(out, data.len());
        emit(out, writer, data);
        out.put_slice(b"\r\n");
      }
      true
    }
    Framing::Close => {
      emit(out, writer, data);
      true
    }
  }
}

/// Ends the body; `false` when it fell short of the declared length.
pub(super) fn finish(out: &mut BytesMut, framing: Framing, trailers: Option<&HeaderMap>) -> bool {
  match framing {
    Framing::Chunked => {
      let fields = trailers
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()));
      h1::last_chunk(out, fields);
      true
    }
    Framing::Length(left) => left == 0,
    Framing::None | Framing::Close => true,
  }
}

/// Queues the bytes collected so far, so a large piece can follow them without a copy.
pub(super) fn flush(out: &mut BytesMut, writer: &mut Writer) {
  if !out.is_empty() {
    writer.push(out.split().freeze());
  }
}

fn emit(out: &mut BytesMut, writer: &mut Writer, data: Bytes) {
  if data.len() <= COPY_LIMIT {
    out.put_slice(&data);
  } else {
    flush(out, writer);
    writer.push(data);
  }
}

fn content_length(out: &mut BytesMut, len: u64) {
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
  h1::field(out, b"content-length", &digits[at..]);
}

fn parse_length(value: &HeaderValue) -> Option<u64> {
  let bytes = value.as_bytes();
  if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
    return None;
  }
  std::str::from_utf8(bytes).ok()?.parse::<u64>().ok()
}

fn has_token(value: &[u8], token: &[u8]) -> bool {
  value
    .split(|&byte| byte == b',')
    .any(|part| part.trim_ascii().eq_ignore_ascii_case(token))
}
