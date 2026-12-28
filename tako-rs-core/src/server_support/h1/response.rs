use bytes::BytesMut;
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::header::CONNECTION;
use http::header::CONTENT_LENGTH;
use http::header::TRANSFER_ENCODING;
use tako_rs_proto::h1;
use tako_rs_proto::h1::BodyEncoder;
use tako_rs_proto::h1::ResponseHead;

/// What the request decided about its response.
pub(super) struct Exchange {
  pub version: h1::Version,
  pub head_request: bool,
  pub keep_alive: bool,
}

impl Exchange {
  /// Writes the status line and fields; returns the body framing and whether the connection
  /// stays open.
  pub(super) fn head(
    &self,
    out: &mut BytesMut,
    status: StatusCode,
    headers: &HeaderMap,
    exact: Option<u64>,
    date: Option<&HeaderValue>,
  ) -> (BodyEncoder, bool) {
    let code = status.as_u16();
    let bodiless = code < 200 || code == 204;
    let declared = headers.get(CONTENT_LENGTH).and_then(parse_length);
    let encoder = if bodiless || code == 304 || self.head_request {
      BodyEncoder::None
    } else if let Some(len) = declared.or(exact) {
      BodyEncoder::Length(len)
    } else if self.version == h1::Version::Http11 {
      BodyEncoder::Chunked
    } else {
      BodyEncoder::Close
    };
    let connection = headers.get(CONNECTION);
    let keep_alive = self.keep_alive
      && encoder != BodyEncoder::Close
      && !connection.is_some_and(|value| has_token(value.as_bytes(), b"close"));

    let reason = status.canonical_reason().unwrap_or("");
    let mut head = ResponseHead::new(out, self.version, code, reason);
    for (name, value) in headers {
      if name == TRANSFER_ENCODING || (bodiless && name == CONTENT_LENGTH) {
        continue;
      }
      head.field(name.as_str().as_bytes(), value.as_bytes());
    }
    if declared.is_none() && !bodiless && code != 304 {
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
    if let Some(date) = date {
      head.field(b"date", date.as_bytes());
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
pub(super) fn rejection(out: &mut BytesMut, error: h1::Error, date: &HeaderValue) {
  let status = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_REQUEST);
  let reason = status.canonical_reason().unwrap_or("");
  let mut head = ResponseHead::new(out, h1::Version::Http11, status.as_u16(), reason);
  head.field(b"content-length", b"0");
  head.field(b"connection", b"close");
  head.field(b"date", date.as_bytes());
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
