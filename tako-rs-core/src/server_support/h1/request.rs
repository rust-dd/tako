use bytes::Bytes;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::Uri;
use http::Version;
use http::uri::PathAndQuery;
use tako_rs_proto::h1;

use crate::body::TakoBody;
use crate::types::Request;

mod names;

/// Builds the request the router sees; `None` when the method, target or a field is not valid.
pub(super) fn build(head: &h1::RequestHead, body: TakoBody) -> Option<Request> {
  let method = Method::from_bytes(head.method()).ok()?;
  let uri = uri(head.target())?;
  let fields = head.fields();
  let mut headers = crate::recycle::take_headers();
  // A recycled map has room already, and checking costs less than `reserve` does.
  if headers.capacity() < fields.len() {
    headers.reserve(fields.len());
  }
  for (name, value) in fields {
    // SAFETY: the parser admits the bytes HeaderValue does: HTAB, space, visible ASCII and
    // obs-text, never CR, LF or another control byte.
    let value = unsafe { HeaderValue::from_maybe_shared_unchecked(value) };
    let name = names::common(name).or_else(|| HeaderName::from_bytes(name).ok())?;
    headers.append(name, value);
  }
  let mut request = Request::new(body);
  *request.method_mut() = method;
  *request.version_mut() = match head.version {
    h1::Version::Http10 => Version::HTTP_10,
    h1::Version::Http11 => Version::HTTP_11,
  };
  // The defaults `Request::new` sets own no memory, so they need no drop.
  std::mem::forget(std::mem::replace(request.uri_mut(), uri));
  std::mem::forget(std::mem::replace(request.headers_mut(), headers));
  Some(request)
}

fn uri(target: Bytes) -> Option<Uri> {
  // An origin-form target, as nearly every one is, needs only the path and query checks.
  if target.len() > 1 && target[0] == b'/' {
    return PathAndQuery::from_maybe_shared(target).ok().map(Uri::from);
  }
  Uri::from_maybe_shared(target).ok()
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
