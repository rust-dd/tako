//! The `Accept-Encoding` syntax, shared by the static files and the compression plugin.

/// The codings a field lists, each with its q-value in thousandths, or `None` for one outside the
/// grammar of RFC 9110.
pub fn codings(field: &str) -> impl Iterator<Item = (&str, Option<u16>)> {
  field.split(',').filter_map(|entry| {
    let mut parts = entry.split(';');
    let coding = parts.next()?.trim();
    let quality = parts.try_fold(1000, |quality, parameter| match parameter.split_once('=') {
      Some((name, value)) if name.trim().eq_ignore_ascii_case("q") => thousandths(value.trim_end()),
      _ => Some(quality),
    });
    (!coding.is_empty()).then_some((coding, quality))
  })
}

fn thousandths(value: &str) -> Option<u16> {
  let (whole, decimals) = value.split_once('.').unwrap_or((value, ""));
  if decimals.len() > 3 || !decimals.bytes().all(|digit| digit.is_ascii_digit()) {
    return None;
  }
  let part = (decimals.bytes().zip([100, 10, 1]))
    .map(|(digit, scale)| u16::from(digit - b'0') * scale)
    .sum::<u16>();
  match whole {
    "0" => Some(part),
    "1" if part == 0 => Some(1000),
    _ => None,
  }
}
