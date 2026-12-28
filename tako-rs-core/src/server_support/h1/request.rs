use bytes::Bytes;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::Uri;
use http::Version;
use tako_rs_proto::h1;

use crate::body::TakoBody;
use crate::types::Request;

/// Builds the request the router sees; `None` when the method, target or a field is not valid.
pub(super) fn build(head: &h1::RequestHead, body: TakoBody) -> Option<Request> {
  let mut request = Request::new(body);
  *request.method_mut() = Method::from_bytes(head.method()).ok()?;
  *request.uri_mut() = Uri::from_maybe_shared(head.target()).ok()?;
  *request.version_mut() = match head.version {
    h1::Version::Http10 => Version::HTTP_10,
    h1::Version::Http11 => Version::HTTP_11,
  };
  let fields = head.fields();
  let mut headers = crate::recycle::take_headers();
  // A recycled map has room already, and checking costs less than `reserve` does.
  if headers.capacity() < fields.len() {
    headers.reserve(fields.len());
  }
  for (name, value) in fields {
    // SAFETY: httparse accepted the value, and it admits the bytes HeaderValue does: HTAB,
    // space, visible ASCII and obs-text, never CR, LF or another control byte.
    let value = unsafe { HeaderValue::from_maybe_shared_unchecked(value) };
    headers.append(HeaderName::from_bytes(name).ok()?, value);
  }
  *request.headers_mut() = headers;
  Some(request)
}

/// Request trailers; fields that do not parse are dropped.
pub(super) fn trailers(fields: Vec<(Bytes, Bytes)>) -> HeaderMap {
  let mut map = HeaderMap::with_capacity(fields.len());
  for (name, value) in fields {
    if let (Ok(name), Ok(value)) = (
      HeaderName::from_bytes(&name),
      HeaderValue::from_maybe_shared(value),
    ) {
      map.append(name, value);
    }
  }
  map
}
