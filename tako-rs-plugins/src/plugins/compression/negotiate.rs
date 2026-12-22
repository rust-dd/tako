use super::encoding::Encoding;

/// RFC 9110 q-values: the highest one wins, `q=0` rejects a coding and unlisted codings follow
/// `*`. Ties go to gzip, then br, deflate and zstd: gzip is the cheapest to produce per request.
pub(crate) fn choose_encoding(header: &str, enabled: &[Encoding]) -> Option<Encoding> {
  const SERVER_ORDER: &[Encoding] = &[
    Encoding::Gzip,
    Encoding::Brotli,
    Encoding::Deflate,
    #[cfg(feature = "zstd")]
    Encoding::Zstd,
  ];
  let mut accepted = [None; SERVER_ORDER.len()];
  let mut wildcard = None;
  for (coding, quality) in header.split(',').filter_map(parse_coding) {
    if coding == "*" {
      wildcard.get_or_insert(quality);
    } else if let Some(index) = SERVER_ORDER
      .iter()
      .position(|encoding| coding.eq_ignore_ascii_case(encoding.as_str()))
    {
      accepted[index].get_or_insert(quality);
    }
  }

  let mut best: Option<(Encoding, f32)> = None;
  for (index, &enc) in SERVER_ORDER.iter().enumerate() {
    let quality = accepted[index].or(wildcard).unwrap_or(0.0);
    if enabled.contains(&enc) && quality > 0.0 && best.is_none_or(|(_, top)| quality > top) {
      best = Some((enc, quality));
    }
  }
  best.map(|(enc, _)| enc)
}

/// Borrows each coding. A missing q is 1.0; per RFC 9110 an entry with an
/// unparsable q is dropped rather than defaulted to full strength.
fn parse_coding(piece: &str) -> Option<(&str, f32)> {
  let mut parts = piece.trim().split(';');
  let coding = parts.next()?.trim();
  if coding.is_empty() {
    return None;
  }
  let mut q = 1.0_f32;
  for param in parts {
    let param = param.trim();
    let qv = param
      .strip_prefix("q=")
      .or_else(|| param.strip_prefix("Q="));
    if let Some(qv) = qv {
      q = qv.parse().ok()?;
    }
  }
  Some((coding, q))
}
