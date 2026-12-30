use http::HeaderMap;
use http::HeaderValue;
use http::header::CONNECTION;
use http::header::CONTENT_LENGTH;
use http::header::HeaderName;
use http::header::TE;
use http::header::TRANSFER_ENCODING;
use http::header::UPGRADE;
use http_body::Frame;
use http_body_util::BodyExt;

use crate::body::TakoBody;
use crate::types::Response;

/// The length that a response's `content-length` fields agree on. None of them counts when they
/// differ or one is no number: a client could read any of them, and the body is always right.
#[derive(Default)]
pub(super) struct Length {
  fields: usize,
  agreed: Option<u64>,
}

impl Length {
  pub(super) fn add(&mut self, value: &HeaderValue) {
    let len = parse_length(value);
    self.agreed = match self.fields {
      0 => len,
      _ => self.agreed.filter(|&agreed| Some(agreed) == len),
    };
    self.fields += 1;
  }

  pub(super) fn agreed(&self) -> Option<u64> {
    self.agreed
  }
}

fn parse_length(value: &HeaderValue) -> Option<u64> {
  let bytes = value.as_bytes();
  if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
    return None;
  }
  std::str::from_utf8(bytes).ok()?.parse::<u64>().ok()
}

/// Leaves the one `content-length` that the fields agree on, if any.
fn settle_length(headers: &mut HeaderMap) {
  let mut length = Length::default();
  for value in headers.get_all(CONTENT_LENGTH) {
    length.add(value);
  }
  match (length.fields, length.agreed) {
    (0, _) | (1, Some(_)) => {}
    (_, Some(len)) => {
      headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
    }
    (_, None) => {
      headers.remove(CONTENT_LENGTH);
    }
  }
}

/// Removes hop-by-hop fields from an HTTP/2 or HTTP/3 response and its trailers, and all but one
/// `content-length`.
pub fn sanitize_response(mut response: Response) -> Response {
  settle_length(response.headers_mut());
  let nominated = strip_connection_headers(response.headers_mut());
  if let Some(trailers) = response.body_mut().trailers_mut() {
    strip_connection_headers(trailers);
    for name in &nominated {
      trailers.remove(name);
    }
    return response;
  }
  if !response.body().is_buffered() {
    let body = std::mem::take(response.body_mut());
    *response.body_mut() =
      TakoBody::new(body.map_frame(move |frame| match frame.into_trailers() {
        Ok(mut trailers) => {
          strip_connection_headers(&mut trailers);
          for name in &nominated {
            trailers.remove(name);
          }
          Frame::trailers(trailers)
        }
        Err(frame) => frame,
      }));
  }
  response
}

const KEEP_ALIVE: HeaderName = HeaderName::from_static("keep-alive");
const PROXY_CONNECTION: HeaderName = HeaderName::from_static("proxy-connection");

fn is_hop_by_hop(name: &HeaderName) -> bool {
  [CONNECTION, TRANSFER_ENCODING, UPGRADE, TE].contains(name)
    || *name == KEEP_ALIVE
    || *name == PROXY_CONNECTION
}

fn strip_connection_headers(headers: &mut HeaderMap) -> Vec<HeaderName> {
  // Almost no response carries one, so one scan spares the hashing of six removals.
  if !headers.keys().any(is_hop_by_hop) {
    return Vec::new();
  }
  let nominated = headers
    .get_all(CONNECTION)
    .iter()
    .filter_map(|value| value.to_str().ok())
    .flat_map(|value| value.split(','))
    .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
    .collect::<Vec<_>>();
  for name in &nominated {
    headers.remove(name);
  }
  for name in [
    CONNECTION,
    KEEP_ALIVE,
    PROXY_CONNECTION,
    TRANSFER_ENCODING,
    UPGRADE,
    TE,
  ] {
    headers.remove(name);
  }
  nominated
}
