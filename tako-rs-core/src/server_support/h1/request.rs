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
pub(super) fn build(head: h1::RequestHead, body: TakoBody) -> Option<Request> {
  let mut request = Request::new(body);
  *request.method_mut() = Method::from_bytes(&head.method).ok()?;
  *request.uri_mut() = Uri::from_maybe_shared(head.target).ok()?;
  *request.version_mut() = match head.version {
    h1::Version::Http10 => Version::HTTP_10,
    h1::Version::Http11 => Version::HTTP_11,
  };
  *request.headers_mut() = headers(head.fields)?;
  Some(request)
}

pub(super) fn headers(fields: Vec<(Bytes, Bytes)>) -> Option<HeaderMap> {
  let mut map = HeaderMap::with_capacity(fields.len());
  for (name, value) in fields {
    map.append(
      HeaderName::from_bytes(&name).ok()?,
      HeaderValue::from_maybe_shared(value).ok()?,
    );
  }
  Some(map)
}
