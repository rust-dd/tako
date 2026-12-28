use std::fmt;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::LazyLock;

use http::HeaderMap;

/// What a job carries besides its payload, such as a trace context or a tenant. Empty ones take
/// no memory, and a clone shares the map.
#[derive(Clone, Default)]
pub struct JobHeaders(Option<Arc<HeaderMap>>);

impl JobHeaders {
  /// The bytes of the names and values, which count as payload for the limits of a queue.
  #[inline]
  pub(crate) fn bytes(&self) -> usize {
    let Some(headers) = &self.0 else {
      return 0;
    };
    (headers.iter())
      .map(|(name, value)| name.as_str().len() + value.len())
      .sum()
  }
}

impl Deref for JobHeaders {
  type Target = HeaderMap;

  fn deref(&self) -> &HeaderMap {
    static EMPTY: LazyLock<HeaderMap> = LazyLock::new(HeaderMap::new);
    self.0.as_deref().unwrap_or_else(|| &EMPTY)
  }
}

impl From<HeaderMap> for JobHeaders {
  fn from(headers: HeaderMap) -> Self {
    Self((!headers.is_empty()).then(|| Arc::new(headers)))
  }
}

impl fmt::Debug for JobHeaders {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    (**self).fmt(f)
  }
}
