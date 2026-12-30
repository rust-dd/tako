//! The hex digits of a percent escape match in either case (RFC 3986, section 6.2.2.1): routes
//! are filed, and paths looked up, with those digits in upper case.

use std::borrow::Cow;

/// `path` with its escapes in upper case.
#[doc(hidden)]
#[must_use]
pub fn canonical_path(path: &str) -> Cow<'_, str> {
  if !has_lower_escape(path) {
    return Cow::Borrowed(path);
  }
  let mut pieces = path.split('%');
  let mut out = String::with_capacity(path.len());
  out.push_str(pieces.next().unwrap_or_default());
  for piece in pieces {
    out.push('%');
    let (digits, rest) = escape(piece).unwrap_or(("", piece));
    out.extend(digits.chars().map(|digit| digit.to_ascii_uppercase()));
    out.push_str(rest);
  }
  Cow::Owned(out)
}

pub(super) fn has_lower_escape(path: &str) -> bool {
  path.as_bytes().windows(3).any(|piece| {
    matches!(piece, [b'%', digits @ ..]
      if digits.iter().all(u8::is_ascii_hexdigit) && digits.iter().any(u8::is_ascii_lowercase))
  })
}

/// The two hex digits that `piece`, which follows a percent sign, starts with, and what is left.
fn escape(piece: &str) -> Option<(&str, &str)> {
  let (digits, rest) = piece.split_at_checked(2)?;
  (digits.bytes().all(|digit| digit.is_ascii_hexdigit())).then_some((digits, rest))
}
