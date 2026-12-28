use bytes::BytesMut;
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::header::CONNECTION;
use http::header::CONTENT_LENGTH;
use http::header::DATE;
use http::header::TRANSFER_ENCODING;
use tako_rs_proto::h1;
use tako_rs_proto::h1::BodyEncoder;
use tako_rs_proto::h1::ResponseHead;

use super::super::wire::PollDate;

/// What the request decided about its response.
pub(super) struct Exchange {
  pub version: h1::Version,
  pub head_request: bool,
  pub keep_alive: bool,
}

impl Exchange {
  /// Writes the status line and fields, adding a `Date` unless one is set; returns the body
  /// framing and whether the connection stays open.
  pub(super) fn head(
    &self,
    out: &mut BytesMut,
    status: StatusCode,
    headers: &HeaderMap,
    exact: Option<u64>,
    date: &mut PollDate,
  ) -> (BodyEncoder, bool) {
    let code = status.as_u16();
    let bodiless = code < 200 || code == 204;
    // Unlike the others, a 205 says that it is empty.
    let reset = code == 205;
    let reason = status.canonical_reason().unwrap_or("");
    let mut head = ResponseHead::new(out, self.version, code, reason);
    // One pass finds the fields the framing depends on, sparing a map lookup for each.
    let mut length = None;
    let mut connection = None;
    let mut dated = false;
    for (name, value) in headers {
      if name == CONTENT_LENGTH {
        length.get_or_insert(value);
        if bodiless || reset {
          continue;
        }
      } else if name == CONNECTION {
        connection.get_or_insert(value);
      } else if name == TRANSFER_ENCODING {
        continue;
      } else if name == DATE {
        dated = true;
      }
      head.field(name.as_str().as_bytes(), value.as_bytes());
    }
    let declared = length.and_then(parse_length);
    let encoder = if bodiless || reset || code == 304 || self.head_request {
      BodyEncoder::None
    } else if let Some(len) = declared.or(exact) {
      BodyEncoder::Length(len)
    } else if self.version == h1::Version::Http11 {
      BodyEncoder::Chunked
    } else {
      BodyEncoder::Close
    };
    let keep_alive = self.keep_alive
      && encoder != BodyEncoder::Close
      && !connection.is_some_and(|value| has_token(value.as_bytes(), b"close"));
    if reset {
      head.content_length(0);
    } else if declared.is_none() && !bodiless && code != 304 {
      match encoder {
        BodyEncoder::Length(len) => head.content_length(len),
        BodyEncoder::Chunked => head.field(b"transfer-encoding", b"chunked"),
        // A HEAD response names the length its GET would have had.
        BodyEncoder::None => {
          if let Some(len) = exact {
            head.content_length(len);
          }
        }
        BodyEncoder::Close => {}
      }
    }
    if !dated {
      head.date(date.get());
    }
    if connection.is_none() {
      match (self.version, keep_alive) {
        (h1::Version::Http11, false) => head.field(b"connection", b"close"),
        (h1::Version::Http10, true) => head.field(b"connection", b"keep-alive"),
        _ => {}
      }
    }
    head.finish();
    (encoder, keep_alive)
  }
}

/// The answer to a head that cannot be served; the connection closes after it.
pub(super) fn rejection(out: &mut BytesMut, error: h1::Error, date: &[u8; 29]) {
  let status = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST);
  let reason = status.canonical_reason().unwrap_or("");
  let mut head = ResponseHead::new(out, h1::Version::Http11, status.as_u16(), reason);
  head.field(b"content-length", b"0");
  head.field(b"connection", b"close");
  head.date(date);
  head.finish();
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
