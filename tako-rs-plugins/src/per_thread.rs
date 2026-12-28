use http::HeaderValue;
use thread_local::ThreadLocal;

/// A configured header value; each thread clones its own copy, so cores share no count.
pub(crate) struct PerThreadValue {
  value: HeaderValue,
  copies: ThreadLocal<HeaderValue>,
}

impl PerThreadValue {
  pub(crate) fn new(value: HeaderValue) -> Self {
    Self {
      value,
      copies: ThreadLocal::new(),
    }
  }

  #[cfg(feature = "plugins")]
  pub(crate) fn value(&self) -> &HeaderValue {
    &self.value
  }

  pub(crate) fn get(&self) -> HeaderValue {
    let copy = || HeaderValue::from_bytes(self.value.as_bytes()).expect("a copied header value");
    self.copies.get_or(copy).clone()
  }
}

impl Clone for PerThreadValue {
  fn clone(&self) -> Self {
    Self::new(self.value.clone())
  }
}
