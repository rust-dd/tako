use std::sync::Arc;

use crate::media_type;

/// Multipart limits, read from a request extension, else from `Router::with_state`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MultipartConfig {
  /// Whole-request body cap in bytes. Typed extraction also applies `BodyLimit`, using
  /// the smaller cap; `None` leaves only that shared cap for typed extraction.
  pub total_size_limit: Option<u64>,
  /// Per-part body cap in bytes; the 1 MiB default bounds text fields, which are buffered whole.
  pub per_part_size_limit: Option<u64>,
  /// Maximum number of parts, 1,000 by default, enforced by both multipart extractors.
  pub max_parts: Option<usize>,
  /// The content types that a part may name, such as `image/png`; `None` or empty allows any. A
  /// file has to name one, a part without a file name need not.
  pub allowed_content_types: Option<Arc<Vec<String>>>,
  /// Size above which `BufferedUploadedFile` spills to disk; `None` keeps uploads in memory.
  /// The typed extractor passes its resolved config to the file reader.
  pub disk_spill_threshold: Option<u64>,
  /// Time limit for reading each whole field.
  /// Only `TakoTypedMultipart` enforces it.
  pub field_timeout: Option<std::time::Duration>,
}

impl Default for MultipartConfig {
  fn default() -> Self {
    Self {
      total_size_limit: None,
      // Bounds per-part allocation so an unconfigured app cannot be exhausted by one upload.
      per_part_size_limit: Some(1024 * 1024),
      // Each file is a temp file, however small it is.
      max_parts: Some(1000),
      allowed_content_types: None,
      disk_spill_threshold: None,
      field_timeout: None,
    }
  }
}

impl MultipartConfig {
  /// Same as `Default`: at most 1,000 parts of up to 1 MiB each.
  pub fn new() -> Self {
    Self::default()
  }

  /// Set a whole-request body cap.
  pub fn total_size_limit(mut self, bytes: u64) -> Self {
    self.total_size_limit = Some(bytes);
    self
  }

  /// Set a per-part body cap.
  pub fn per_part_size_limit(mut self, bytes: u64) -> Self {
    self.per_part_size_limit = Some(bytes);
    self
  }

  /// Set the maximum number of parts, 1,000 by default.
  pub fn max_parts(mut self, n: usize) -> Self {
    self.max_parts = Some(n);
    self
  }

  /// Limit the time to read each whole field.
  pub fn field_timeout(mut self, d: std::time::Duration) -> Self {
    self.field_timeout = Some(d);
    self
  }

  /// Replace the content types that a part may name; a file has to name one.
  pub fn allowed_content_types<I, S>(mut self, types: I) -> Self
  where
    I: IntoIterator<Item = S>,
    S: Into<String>,
  {
    self.allowed_content_types = Some(Arc::new(types.into_iter().map(Into::into).collect()));
    self
  }

  /// Set the size above which `BufferedUploadedFile` spills to disk.
  pub fn disk_spill_threshold(mut self, bytes: u64) -> Self {
    self.disk_spill_threshold = Some(bytes);
    self
  }

  pub(crate) fn lookup(req_ext: &http::Extensions) -> MultipartConfig {
    tako_rs_core::state::configured(req_ext, Self::clone).unwrap_or_default()
  }

  pub(crate) fn content_type_ok(&self, ct: Option<&str>) -> bool {
    let Some(allow) = self.allowed_content_types.as_ref() else {
      return true;
    };
    if allow.is_empty() {
      return true;
    }
    let ct = ct.unwrap_or("").as_bytes();
    (allow.iter()).any(|allowed| media_type::matches(ct, allowed))
  }
}
