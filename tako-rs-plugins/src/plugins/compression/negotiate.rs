use tako_rs_core::accept_encoding::codings;

use super::encoding::Encoding;

const SERVER_ORDER: &[Encoding] = &[
  Encoding::Gzip,
  Encoding::Brotli,
  Encoding::Deflate,
  #[cfg(feature = "zstd")]
  Encoding::Zstd,
];

/// What the `Accept-Encoding` fields read so far say, where the first mention of a coding counts.
#[derive(Default)]
pub(super) struct Accepted {
  qualities: [Option<u16>; SERVER_ORDER.len()],
  wildcard: Option<u16>,
}

impl Accepted {
  pub(super) fn read(&mut self, field: &str) {
    for (coding, quality) in codings(field) {
      let Some(quality) = quality else {
        continue;
      };
      if coding == "*" {
        self.wildcard.get_or_insert(quality);
      } else if let Some(index) = SERVER_ORDER
        .iter()
        .position(|encoding| coding.eq_ignore_ascii_case(encoding.as_str()))
      {
        self.qualities[index].get_or_insert(quality);
      }
    }
  }

  /// RFC 9110 q-values: the highest one wins, `q=0` rejects a coding and unlisted codings follow
  /// `*`. Ties go to gzip, then br, deflate and zstd: gzip is the cheapest to produce per request.
  pub(super) fn choose(&self, enabled: &[Encoding]) -> Option<Encoding> {
    let mut best = None::<(Encoding, u16)>;
    for (quality, &encoding) in self.qualities.iter().zip(SERVER_ORDER) {
      let quality = quality.or(self.wildcard).unwrap_or(0);
      if quality > best.map_or(0, |(_, top)| top) && enabled.contains(&encoding) {
        best = Some((encoding, quality));
      }
    }
    best.map(|(encoding, _)| encoding)
  }
}

#[cfg(test)]
pub(super) fn choose_encoding(field: &str, enabled: &[Encoding]) -> Option<Encoding> {
  let mut accepted = Accepted::default();
  accepted.read(field);
  accepted.choose(enabled)
}
