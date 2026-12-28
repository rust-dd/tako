use std::future::poll_fn;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use bytes::Bytes;
use futures_util::Stream;
use http::HeaderMap;
use tako_rs_core::extractors::body::BodyReadError;
use tako_rs_core::extractors::body::Parts;

use super::MultipartConfig;
use super::MultipartError;
use super::head::Head;
use super::reader::Reader;

/// One part of a form. Its data arrive in pieces, through [`Field::chunk`] or as a `Stream`;
/// dropping it skips the rest of them.
pub struct Field<'a> {
  reader: &'a mut Reader,
  config: &'a MultipartConfig,
  head: Head,
  index: usize,
}

impl std::fmt::Debug for Field<'_> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Field")
      .field("name", &self.head.name)
      .field("file_name", &self.head.file_name)
      .field("content_type", &self.head.content_type)
      .finish_non_exhaustive()
  }
}

impl<'a> Field<'a> {
  pub(super) fn new(
    reader: &'a mut Reader,
    config: &'a MultipartConfig,
    head: Head,
    index: usize,
  ) -> Self {
    Self {
      reader,
      config,
      head,
      index,
    }
  }

  pub fn name(&self) -> Option<&str> {
    self.head.name.as_deref()
  }

  pub(super) fn take_name(&mut self) -> Option<String> {
    self.head.name.take()
  }

  /// The name the client gave the file, which is not safe to use as a path.
  pub fn file_name(&self) -> Option<&str> {
    self.head.file_name.as_deref()
  }

  /// The `Content-Type` as the client sent it.
  pub fn content_type(&self) -> Option<&str> {
    self.head.content_type.as_deref()
  }

  pub(super) fn take_file(&mut self) -> (Option<String>, Option<String>) {
    (self.head.file_name.take(), self.head.content_type.take())
  }

  /// All headers of the part; of a repeated one, the last.
  pub fn headers(&self) -> &HeaderMap {
    self.head.headers()
  }

  /// The limits that apply to the form.
  pub fn config(&self) -> &'a MultipartConfig {
    self.config
  }

  /// How many parts came before this one.
  pub fn index(&self) -> usize {
    self.index
  }

  /// The next piece of the data, or `None` at the end. A piece shares the memory it was
  /// received in, so copy what you keep of a large one.
  pub async fn chunk(&mut self) -> Result<Option<Bytes>, MultipartError> {
    poll_fn(|cx| self.poll_chunk(cx)).await
  }

  pub(super) fn poll_chunk(
    &mut self,
    cx: &mut Context<'_>,
  ) -> Poll<Result<Option<Bytes>, MultipartError>> {
    let polled = self.reader.poll_data(cx);
    polled.map_err(|error| match error {
      MultipartError::FieldTooLarge { limit, .. } => MultipartError::FieldTooLarge {
        limit,
        field: self.head.name.take(),
      },
      error => error,
    })
  }

  /// The most that can still come, or 0 if the client declared no length.
  pub(super) fn left(&self) -> usize {
    self.reader.left().unwrap_or(0)
  }

  /// The field keeps at most `bytes` in memory; a longer one goes to disk whole.
  pub(super) fn keeps(&mut self, bytes: u64) {
    self.reader.begin(bytes);
  }

  /// All data of the field, in one buffer.
  pub async fn bytes(mut self) -> Result<Bytes, MultipartError> {
    let Some(first) = self.chunk().await? else {
      return Ok(Bytes::new());
    };
    if self.reader.field_ended() {
      return Ok(first);
    }
    let mut parts = Parts::new(self.left().saturating_add(first.len()));
    parts.push(first);
    while let Some(piece) = self.chunk().await? {
      parts.push(piece);
    }
    Ok(parts.finish())
  }

  /// All data of the field, as UTF-8 text.
  pub async fn text(self) -> Result<String, MultipartError> {
    String::from_utf8(self.bytes().await?.into())
      .map_err(|_| MultipartError::Read(BodyReadError::InvalidUtf8))
  }
}

impl Stream for Field<'_> {
  type Item = Result<Bytes, MultipartError>;

  fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    // An error is the last item.
    if self.reader.failed() {
      return Poll::Ready(None);
    }
    Poll::Ready(ready!(self.poll_chunk(cx)).transpose())
  }
}
