use http::HeaderValue;
use http::Method;
use http::header;
use tako_rs_core::types::Request;

use crate::middleware::session::SameSite;
use crate::origin;

pub(crate) fn generate_csrf_token() -> String {
  // 122 random bits: unguessable, but do not advertise it as 128-bit secure.
  uuid::Uuid::new_v4().simple().to_string()
}

pub(crate) fn is_unsafe_method(method: &Method) -> bool {
  !matches!(
    *method,
    Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
  )
}

pub(crate) fn path_is_exempt(path: &str, exemptions: &[String]) -> bool {
  exemptions.iter().any(|prefix| {
    let prefix = prefix.trim_end_matches('/');
    path == prefix
      || path
        .strip_prefix(prefix)
        .is_some_and(|suffix| suffix.starts_with('/'))
  })
}

/// Whether `Origin` or `Referer` names an allow-listed origin.
pub(crate) fn origin_trusted(req: &Request, allow: &[String]) -> bool {
  !allow.is_empty()
    && [header::ORIGIN, header::REFERER].iter().any(|name| {
      req
        .headers()
        .get(name)
        .and_then(|value| origin::of(value.to_str().ok()?))
        .is_some_and(|origin| allow.contains(&origin))
    })
}

/// Whether a `Set-Cookie` line is for the cookie `name`.
pub(crate) fn sets(line: &HeaderValue, name: &str) -> bool {
  let pair = line.to_str().ok().and_then(|line| line.split_once('='));
  pair.is_some_and(|(set, _)| set.trim() == name)
}

pub(crate) fn build_cookie(name: &str, token: &str, secure: bool, same_site: SameSite) -> String {
  let secure = secure || matches!(same_site, SameSite::None);
  let parts = [
    name,
    "=",
    token,
    "; Path=/; SameSite=",
    same_site.as_str(),
    if secure { "; Secure" } else { "" },
  ];
  parts.concat()
}
