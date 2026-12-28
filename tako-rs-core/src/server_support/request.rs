use bytes::BufMut;
#[cfg(feature = "http2")]
use bytes::Bytes;
use bytes::BytesMut;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::Uri;
use http::Version;
use http::header::COOKIE;
use http::uri::Authority;
use http::uri::PathAndQuery;
use http::uri::Scheme;
use tako_rs_proto::fields::Field;
use tako_rs_proto::fields::RequestHead;

use crate::body::TakoBody;
use crate::types::Request;

/// Builds the request the router sees; `None` when a value does not parse as HTTP. The fields
/// are moved out, leaving `head.fields` empty for the engine to reuse.
pub fn build(head: &mut RequestHead, body: TakoBody, version: Version) -> Option<Request> {
  let mut parts = http::uri::Parts::default();
  if let Some(scheme) = &head.scheme {
    parts.scheme = Some(Scheme::try_from(&scheme[..]).ok()?);
  }
  if let Some(authority) = head.authority.take() {
    parts.authority = Some(Authority::from_maybe_shared(authority).ok()?);
  }
  if let Some(path) = head.path.take() {
    parts.path_and_query = Some(PathAndQuery::from_maybe_shared(path).ok()?);
  }
  let mut request = Request::new(body);
  *request.method_mut() = Method::from_bytes(&head.method).ok()?;
  *request.uri_mut() = Uri::from_parts(parts).ok()?;
  *request.version_mut() = version;
  *request.headers_mut() = headers(head.fields.drain(..))?;
  Some(request)
}

/// Request trailers; fields that do not parse are dropped.
pub fn trailers(fields: Vec<Field>) -> HeaderMap {
  headers(fields.into_iter()).unwrap_or_default()
}

/// Response trailers as the engine queues them.
#[cfg(feature = "http2")]
pub(super) fn trailer_fields(map: &HeaderMap) -> Vec<(Bytes, Bytes, bool)> {
  map
    .iter()
    .map(|(name, value)| {
      (
        Bytes::copy_from_slice(name.as_str().as_bytes()),
        Bytes::copy_from_slice(value.as_bytes()),
        value.is_sensitive(),
      )
    })
    .collect()
}

fn headers(fields: impl ExactSizeIterator<Item = Field>) -> Option<HeaderMap> {
  let mut map = crate::recycle::take_headers();
  map.reserve(fields.len());
  let mut cookie = None::<BytesMut>;
  for field in fields {
    let name = HeaderName::from_bytes(&field.name).ok()?;
    if name == COOKIE {
      // RFC 9113, section 8.2.3: cookie crumbs are joined back into one field.
      let joined = cookie.get_or_insert_with(BytesMut::new);
      if !joined.is_empty() {
        joined.put_slice(b"; ");
      }
      joined.put_slice(&field.value);
      continue;
    }
    // SAFETY: the engine's request validation rejects every control byte but HTAB, and DEL,
    // which is the whole of what HeaderValue refuses.
    let mut value = unsafe { HeaderValue::from_maybe_shared_unchecked(field.value) };
    value.set_sensitive(field.sensitive);
    map.append(name, value);
  }
  if let Some(cookie) = cookie {
    map.insert(
      COOKIE,
      HeaderValue::from_maybe_shared(cookie.freeze()).ok()?,
    );
  }
  Some(map)
}
