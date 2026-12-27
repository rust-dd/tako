use http::HeaderMap;
use http::HeaderValue;
use http::Method;
use http::header::IF_MODIFIED_SINCE;
use http::header::IF_NONE_MATCH;
use http::header::LAST_MODIFIED;
use tako_rs_core::types::Request;

/// What a request asks of its response.
pub enum Validators {
  /// Neither a GET nor a HEAD.
  Unsafe,
  None,
  Some(Box<Conditions>),
}

pub struct Conditions {
  if_none_match: Vec<HeaderValue>,
  if_modified_since: Option<HeaderValue>,
}

impl Validators {
  pub(super) fn of(req: &Request) -> Self {
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
      return Self::Unsafe;
    }
    let mut dates = req.headers().get_all(IF_MODIFIED_SINCE).iter();
    let tags = req.headers().get_all(IF_NONE_MATCH);
    let conditions = Conditions {
      if_none_match: tags.iter().cloned().collect::<Vec<_>>(),
      if_modified_since: dates.next().filter(|_| dates.next().is_none()).cloned(),
    };
    if conditions.if_none_match.is_empty() && conditions.if_modified_since.is_none() {
      return Self::None;
    }
    Self::Some(Box::new(conditions))
  }

  /// Whether `If-None-Match` lists `etag` or is a wildcard.
  pub(super) fn matches(&self, etag: &[u8]) -> bool {
    matches!(self, Self::Some(conditions) if weak_match(&conditions.if_none_match, etag))
  }

  pub(super) fn match_any(&self) -> bool {
    matches!(self, Self::Some(conditions) if matches_any(&conditions.if_none_match))
  }

  /// `If-None-Match` replaces the date.
  pub(super) fn not_modified(&self, headers: &HeaderMap) -> bool {
    let Self::Some(conditions) = self else {
      return false;
    };
    let since = (conditions.if_modified_since.as_ref())
      .filter(|_| conditions.if_none_match.is_empty())
      .and_then(|value| value.to_str().ok());
    let modified = (headers.get(LAST_MODIFIED)).and_then(|value| value.to_str().ok());
    matches!((since, modified), (Some(since), Some(modified)) if not_modified_since(since, modified))
  }
}

fn matches_any(if_none_match: &[HeaderValue]) -> bool {
  matches!(if_none_match, [value] if value.as_bytes().trim_ascii() == b"*")
}

fn weak_match(if_none_match: &[HeaderValue], etag: &[u8]) -> bool {
  if matches_any(if_none_match) {
    return true;
  }
  let etag = etag.strip_prefix(b"W/").unwrap_or(etag);
  if_none_match.iter().any(|value| {
    let mut quoted = false;
    value
      .as_bytes()
      .split(|&byte| {
        if byte == b'"' {
          quoted = !quoted;
        }
        byte == b',' && !quoted
      })
      .any(|raw| {
        let raw = raw.trim_ascii();
        raw.strip_prefix(b"W/").unwrap_or(raw) == etag
      })
  })
}

/// Compares parsed dates: RFC 9110 §5.6.7 allows IMF-fixdate, RFC 850 and asctime forms.
fn not_modified_since(if_modified_since: &str, last_modified: &str) -> bool {
  match (
    httpdate::parse_http_date(if_modified_since.trim()),
    httpdate::parse_http_date(last_modified.trim()),
  ) {
    (Ok(ims), Ok(lm)) => ims >= lm,
    _ => false,
  }
}
