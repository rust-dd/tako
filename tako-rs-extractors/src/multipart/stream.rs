use std::future::poll_fn;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use super::Field;
use super::MultipartConfig;
use super::MultipartError;
use super::reader::Reader;

/// The parts of a form, one after the other, within the configured limits on their size, number
/// and content types.
pub struct MultipartFields {
  reader: Reader,
  config: MultipartConfig,
  count: usize,
}

impl MultipartFields {
  pub(super) fn new(reader: Reader, config: MultipartConfig) -> Self {
    Self {
      reader,
      config,
      count: 0,
    }
  }

  /// Counts what the last field keeps until the form is complete.
  pub(super) fn kept(&mut self) {
    self.reader.end();
  }

  /// The next part, or `None` at the end of the form. What is left of the part before is skipped.
  pub async fn next_field(&mut self) -> Result<Option<Field<'_>>, MultipartError> {
    match poll_fn(|cx| self.poll_head(cx)).await? {
      Some(head) => Ok(Some(self.field(head))),
      None => Ok(None),
    }
  }

  /// [`MultipartFields::next_field`] for code that polls.
  pub fn poll_next_field(
    &mut self,
    cx: &mut Context<'_>,
  ) -> Poll<Result<Option<Field<'_>>, MultipartError>> {
    Poll::Ready(match ready!(self.poll_head(cx))? {
      Some(head) => Ok(Some(self.field(head))),
      None => Ok(None),
    })
  }

  fn field(&mut self, head: super::head::Head) -> Field<'_> {
    Field::new(&mut self.reader, &self.config, head, self.count - 1)
  }

  fn poll_head(
    &mut self,
    cx: &mut Context<'_>,
  ) -> Poll<Result<Option<super::head::Head>, MultipartError>> {
    if self.config.max_parts.is_some_and(|max| self.count > max) {
      return Poll::Ready(Err(MultipartError::TooManyParts));
    }
    let Some(head) = ready!(self.reader.poll_head(cx))? else {
      return Poll::Ready(Ok(None));
    };
    self.count += 1;
    if self.config.max_parts.is_some_and(|max| self.count > max) {
      return Poll::Ready(Err(MultipartError::TooManyParts));
    }
    let content_type = head.content_type.as_deref();
    // Browsers send a text field without a type.
    let checked = head.file_name.is_some() || content_type.is_some();
    if checked && !self.config.content_type_ok(content_type) {
      return Poll::Ready(Err(MultipartError::DisallowedContentType(
        content_type.unwrap_or_default().to_owned(),
      )));
    }
    Poll::Ready(Ok(Some(head)))
  }
}
