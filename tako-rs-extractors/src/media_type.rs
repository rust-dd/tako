//! Media types, which compare without case and may have parameters after them.

/// Whether `value` is the media type `expected`, with or without parameters.
pub(crate) fn matches(value: &[u8], expected: &str) -> bool {
  let (start, rest) = value.split_at(expected.len().min(value.len()));
  start.eq_ignore_ascii_case(expected.as_bytes())
    && matches!(rest.first(), None | Some(b';' | b' ' | b'\t'))
}

/// Whether a request's `Content-Type` is one of `expected`.
pub(crate) fn declared(headers: &http::HeaderMap, expected: &[&str]) -> bool {
  let value = headers.get(http::header::CONTENT_TYPE);
  value.is_some_and(|value| (expected.iter()).any(|kind| matches(value.as_bytes(), kind)))
}
