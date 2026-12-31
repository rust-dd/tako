use http::HeaderMap;
use http::header;

use super::conditional::etag_match;
use crate::body::TakoBody;
use crate::extractors::range::byte_ranges;
use crate::extractors::range::parse_one;
use crate::types::Response;

pub(crate) enum RequestedRange {
  Full,
  Partial { start: u64, length: u64 },
  Unsatisfiable,
}

pub(crate) fn requested_range(
  headers: &HeaderMap,
  size: u64,
  etag: Option<&str>,
) -> RequestedRange {
  use RequestedRange::Full;
  use RequestedRange::Partial;
  use RequestedRange::Unsatisfiable;
  if let Some(value) = headers.get(header::IF_RANGE) {
    // File timestamps alone cannot establish the strong validation If-Range requires.
    let matched = value
      .to_str()
      .ok()
      .zip(etag)
      .is_some_and(|(value, etag)| etag_match(value, etag, true));
    if !matched {
      return Full;
    }
  }
  let mut values = headers.get_all(header::RANGE).iter();
  let (Some(value), None) = (values.next(), values.next()) else {
    return Full;
  };
  // A header that is malformed or asks for several ranges is ignored.
  let spec = (value.to_str().ok())
    .and_then(|value| byte_ranges(value).ok()?)
    .filter(|ranges| size != 0 && !ranges.contains(','))
    .and_then(|range| parse_one(range).ok());
  let Some(spec) = spec else {
    return Full;
  };
  match spec.resolve(size) {
    Some((start, last)) => Partial {
      start,
      length: last - start + 1,
    },
    None => Unsatisfiable,
  }
}

pub(crate) fn unsatisfiable(size: u64) -> Response {
  http::Response::builder()
    .status(http::StatusCode::RANGE_NOT_SATISFIABLE)
    .header(header::CONTENT_RANGE, format!("bytes */{size}"))
    .body(TakoBody::empty())
    .expect("valid file range response")
}
