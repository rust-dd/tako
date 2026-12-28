//! Settings that can never work fail where they are made, not in silence on every request.

use http::HeaderName;

use crate::middleware::session::SameSite;

#[track_caller]
pub(crate) fn header_name(name: &str) -> HeaderName {
  let Ok(parsed) = name.parse::<HeaderName>() else {
    panic!("{name:?} is not a header name");
  };
  parsed
}

/// A secret that requests carry in a header, where white space around it gets lost. An empty one,
/// such as from an unset variable, would let everyone in.
#[track_caller]
pub(crate) fn secret(what: &str, secret: String) -> String {
  assert!(!secret.is_empty(), "the {what} is empty");
  assert!(
    secret.trim() == secret,
    "the {what} starts or ends with white space"
  );
  secret
}

/// Cookie names are tokens, like the names of headers.
#[track_caller]
pub(crate) fn cookie_name(name: &str) -> String {
  assert!(
    name.parse::<HeaderName>().is_ok(),
    "{name:?} is not a cookie name"
  );
  name.to_owned()
}

#[track_caller]
pub(crate) fn path(path: String) -> String {
  assert!(path.starts_with('/'), "the path {path:?} must start with /");
  path
}

#[track_caller]
pub(crate) fn cookie_path(path: &str) -> String {
  let plain = path.bytes().all(|b| matches!(b, b' '..=b'~') && b != b';');
  assert!(
    plain && path.starts_with('/'),
    "{path:?} is not a cookie path"
  );
  path.to_owned()
}

#[track_caller]
pub(crate) fn cookie_domain(domain: &str) -> String {
  let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._".contains(&b);
  assert!(
    !domain.is_empty() && domain.bytes().all(plain),
    "{domain:?} is not a cookie domain"
  );
  domain.to_owned()
}

/// Browsers drop a cookie whose attributes do not fit its name or each other.
pub(crate) fn cookie(
  name: &str,
  secure: bool,
  same_site: SameSite,
  path: &str,
  domain: Option<&str>,
) {
  let prefixed = |prefix: &str| {
    (name.get(..prefix.len())).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
  };
  let (host, bound) = (prefixed("__Host-"), prefixed("__Secure-"));
  assert!(
    secure || !(host || bound || same_site == SameSite::None),
    "browsers drop the cookie {name:?}: its prefix or SameSite=None requires Secure"
  );
  assert!(
    !host || (path == "/" && domain.is_none()),
    "browsers drop the cookie {name:?}: __Host- requires the path / and no domain"
  );
}
