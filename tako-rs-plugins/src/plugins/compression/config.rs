use super::encoding::Encoding;

#[derive(Clone, Default)]
#[non_exhaustive]
pub enum ContentTypePolicy {
  /// Default heuristic: text/*, anything containing `json`, `javascript`, `xml`.
  #[default]
  Default,
  /// Exact MIME types (case-insensitive). E.g. `["application/json", "text/html"]`.
  Exact(Vec<String>),
  /// MIME prefixes (case-insensitive). E.g. `["text/", "application/x-json-"]`.
  Prefix(Vec<String>),
  /// Receives the MIME type without parameters.
  Custom(std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync + 'static>),
}

impl ContentTypePolicy {
  /// `mime` is the content type without its parameters.
  pub(crate) fn matches(&self, mime: &str) -> bool {
    match self {
      Self::Default => {
        mime.starts_with("text/")
          || holds(mime, b"json")
          || holds(mime, b"javascript")
          || holds(mime, b"xml")
      }
      Self::Exact(list) => list.iter().any(|m| m.eq_ignore_ascii_case(mime)),
      Self::Prefix(list) => {
        let lc = mime.to_ascii_lowercase();
        list.iter().any(|m| lc.starts_with(&m.to_ascii_lowercase()))
      }
      Self::Custom(f) => f(mime),
    }
  }
}

/// `str::contains` for a short needle in a short type, without building a substring searcher.
fn holds(mime: &str, needle: &[u8]) -> bool {
  mime.as_bytes().ends_with(needle) || mime.as_bytes().windows(needle.len()).any(|w| w == needle)
}

/// The setters of [`CompressionBuilder`](super::CompressionBuilder) say what each field does.
#[derive(Clone)]
pub(crate) struct Config {
  /// Order is ignored: on equal q-values negotiation prefers gzip, then Brotli, DEFLATE and
  /// Zstandard.
  pub(crate) enabled: Vec<Encoding>,
  pub(crate) min_size: usize,
  pub(crate) blocking_threshold: usize,
  pub(crate) gzip_level: u32,
  pub(crate) brotli_level: u32,
  pub(crate) deflate_level: u32,
  #[cfg(feature = "zstd")]
  pub(crate) zstd_level: i32,
  pub(crate) stream: bool,
  pub(crate) content_types: ContentTypePolicy,
  pub(crate) protect_sensitive: bool,
}

impl Default for Config {
  fn default() -> Self {
    Self {
      enabled: vec![Encoding::Gzip, Encoding::Brotli, Encoding::Deflate],
      min_size: 1024,
      blocking_threshold: 64 * 1024,
      gzip_level: 1,
      brotli_level: 3,
      deflate_level: 5,
      #[cfg(feature = "zstd")]
      zstd_level: 3,
      stream: false,
      content_types: ContentTypePolicy::default(),
      protect_sensitive: true,
    }
  }
}
