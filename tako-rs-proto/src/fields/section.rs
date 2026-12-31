use std::mem;

use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::Uri;
use http::header::CONTENT_LENGTH;
use http::header::COOKIE;
use http::header::HOST;
use http::uri::Authority;
use http::uri::PathAndQuery;
use http::uri::Scheme;

use super::Malformed;
use super::RequestHead;
use super::field::Field;
use crate::recycle;

/// The fields of one field section as they are decoded: a request's head or its trailers.
#[derive(Debug)]
pub struct Section {
  method: Option<Method>,
  /// With whether it is `http` or `https`, in any case.
  scheme: Option<(Scheme, bool)>,
  authority: Option<Authority>,
  /// With the first byte that was sent.
  path: Option<(PathAndQuery, u8)>,
  protocol: Option<Bytes>,
  headers: HeaderMap,
  cookie: Cookie,
  length: Option<u64>,
  not_request: bool,
  not_trailers: bool,
  /// `http` cannot hold all names: no request, and trailers are dropped.
  unparsable: bool,
}

#[derive(Debug)]
enum Cookie {
  None,
  One(HeaderValue),
  Joined(BytesMut),
}

impl Default for Section {
  fn default() -> Self {
    Self {
      method: None,
      scheme: None,
      authority: None,
      path: None,
      protocol: None,
      headers: recycle::take_headers(),
      cookie: Cookie::None,
      length: None,
      not_request: false,
      not_trailers: false,
      unparsable: false,
    }
  }
}

impl Drop for Section {
  fn drop(&mut self) {
    recycle::recycle_headers(mem::take(&mut self.headers));
  }
}

impl Section {
  pub(crate) fn push(&mut self, field: &Field, sensitive: bool) {
    let first = match field {
      Field::Header(name, value) => return self.push_header(name, value, sensitive),
      Field::Unparsable(_) => {
        self.unparsable = true;
        return;
      }
      Field::Malformed(_) => false,
      Field::Method(method) => set(&mut self.method, method.clone()),
      Field::Scheme { scheme, http } => set(&mut self.scheme, (scheme.clone(), *http)),
      Field::Authority(authority) => set(&mut self.authority, authority.clone()),
      Field::Path { path, first } => set(&mut self.path, (path.clone(), *first)),
      Field::Protocol(protocol) => set(&mut self.protocol, protocol.clone()),
    };
    // Pseudo-header fields come first (section 8.3), once each, and never in trailers.
    self.not_trailers = true;
    self.not_request |= !first || !self.headers.is_empty() || !matches!(self.cookie, Cookie::None);
  }

  fn push_header(&mut self, name: &HeaderName, value: &HeaderValue, sensitive: bool) {
    if *name == COOKIE {
      self.push_cookie(value);
      return;
    }
    if *name == CONTENT_LENGTH {
      let length = content_length(value.as_bytes());
      let same = |length| self.length.is_none_or(|seen| seen == length);
      self.not_request |= !length.is_some_and(same);
      self.length = length;
    }
    let mut value = value.clone();
    value.set_sensitive(sensitive);
    // Only a header list limit far above the default lets a map fill up.
    self.unparsable |= self.headers.try_append(name.clone(), value).is_err();
  }

  /// RFC 9113, section 8.2.3: cookie crumbs are joined back into one field. An empty one would
  /// end it in a space, which section 8.2.1 forbids.
  fn push_cookie(&mut self, crumb: &HeaderValue) {
    if crumb.is_empty() && !matches!(self.cookie, Cookie::None) {
      return;
    }
    let mut joined = match mem::replace(&mut self.cookie, Cookie::None) {
      Cookie::None => {
        self.cookie = Cookie::One(crumb.clone());
        return;
      }
      Cookie::One(first) => {
        let mut joined = BytesMut::with_capacity((first.len() + 2 + crumb.len()).max(256));
        joined.put_slice(first.as_bytes());
        joined
      }
      Cookie::Joined(joined) => joined,
    };
    if !joined.is_empty() {
      joined.put_slice(b"; ");
    }
    joined.put_slice(crumb.as_bytes());
    self.cookie = Cookie::Joined(joined);
  }

  /// The request these fields make, and its `content-length`.
  pub fn into_request(
    mut self,
    extended_connect: bool,
  ) -> Result<(RequestHead, Option<u64>), Malformed> {
    if self.not_request || self.unparsable {
      return Err(Malformed);
    }
    let method = self.method.take().ok_or(Malformed)?;
    let valid = match (&self.protocol, method == Method::CONNECT) {
      (Some(_), true) => extended_connect && self.has_target(&method),
      (Some(_), false) => false,
      (None, true) => self.scheme.is_none() && self.path.is_none() && self.authority.is_some(),
      (None, false) => self.has_target(&method),
    };
    if !valid {
      return Err(Malformed);
    }
    let mut parts = http::uri::Parts::default();
    parts.scheme = self.scheme.take().map(|(scheme, _)| scheme);
    parts.authority = self.authority.take();
    parts.path_and_query = self.path.take().map(|(path, _)| path);
    let head = RequestHead {
      method,
      uri: Uri::from_parts(parts).map_err(|_| Malformed)?,
      protocol: self.protocol.take(),
      headers: self.take_headers(),
    };
    Ok((head, self.length))
  }

  /// Trailers carry regular fields only.
  pub fn into_trailers(mut self) -> Result<HeaderMap, Malformed> {
    if self.not_trailers {
      return Err(Malformed);
    }
    if self.unparsable {
      return Ok(HeaderMap::new());
    }
    Ok(self.take_headers())
  }

  fn take_headers(&mut self) -> HeaderMap {
    let mut headers = mem::take(&mut self.headers);
    let cookie = match mem::replace(&mut self.cookie, Cookie::None) {
      Cookie::None => None,
      Cookie::One(value) => Some(value),
      Cookie::Joined(joined) => HeaderValue::from_maybe_shared(joined.freeze()).ok(),
    };
    if let Some(cookie) = cookie {
      headers.insert(COOKIE, cookie);
    }
    headers
  }

  fn has_target(&self, method: &Method) -> bool {
    let (Some((_, http)), Some((_, first))) = (&self.scheme, &self.path) else {
      return false;
    };
    match first {
      b'/' => true,
      b'*' => *method == Method::OPTIONS,
      _ => !http,
    }
  }

  /// RFC 9114, section 4.3.1: an http or https request names its authority in `:authority` or
  /// `host`, neither empty, the same value when both are there.
  pub(crate) fn check_authority(&self) -> Result<(), Malformed> {
    if !matches!(self.scheme, Some((_, true))) {
      return Ok(());
    }
    let authority = self.authority.as_ref().map(|name| name.as_str().as_bytes());
    let host = self.headers.get(HOST).map(HeaderValue::as_bytes);
    match (authority, host) {
      (None, None) | (_, Some(b"")) => Err(Malformed),
      (Some(authority), Some(host)) if authority != host => Err(Malformed),
      _ => Ok(()),
    }
  }
}

/// Fills `slot`; false if it was taken.
fn set<T>(slot: &mut Option<T>, value: T) -> bool {
  slot.replace(value).is_none()
}

/// A `Content-Length`, which may repeat the same number as a list; an empty value or element is
/// invalid, unlike in other lists.
pub(crate) fn content_length(value: &[u8]) -> Option<u64> {
  let mut seen = None;
  for part in value.split(|&b| b == b',') {
    let part = part.trim_ascii();
    if part.is_empty() || part.len() > 19 || !part.iter().all(u8::is_ascii_digit) {
      return None;
    }
    let parsed = part.iter().fold(0u64, |n, &d| n * 10 + u64::from(d - b'0'));
    if seen.replace(parsed).is_some_and(|prev| prev != parsed) {
      return None;
    }
  }
  seen
}
