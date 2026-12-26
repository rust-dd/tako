use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use http::header::CONTENT_TYPE;
use http_body_util::BodyExt;
use multer::Multipart;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::Ready;
use tako_rs_core::extractors::body::BodyLimit;
use tako_rs_core::types::Request;

use super::cleanup::PendingUploads;
use super::content::Content;
use super::content::Object;
use super::counted::Counted;
use super::counted::Kept;
use super::runtime::timeout;
use crate::multipart::FromMultipartField;
use crate::multipart::MultipartConfig;
use crate::multipart::MultipartError;
use crate::multipart::MultipartFields;
use crate::multipart::TypedMultipartError;

/// A field stream enforcing [`MultipartConfig`]'s size, part-count, and content-type limits.
///
/// # Examples
///
/// ```rust,no_run
/// use tako::extractors::multipart::TakoMultipart;
/// use tako::extractors::FromRequest;
/// use tako::types::{Request, Response};
/// use tako::responder::Responder;
///
/// async fn manual_multipart_handler(mut req: Request) -> Result<(), Response> {
///     let TakoMultipart(mut multipart) = TakoMultipart::from_request(&mut req).await.map_err(Responder::into_response)?;
///
///     while let Some(field) = multipart.next_field().await.map_err(|_|
///         (http::StatusCode::BAD_REQUEST, "Invalid multipart field").into_response()
///     )? {
///         if let Some(name) = field.name() {
///             println!("Field name: {}", name);
///             if let Some(filename) = field.file_name() {
///                 println!("File: {}", filename);
///             }
///         }
///     }
///
///     Ok(())
/// }
/// ```
#[doc(alias = "multipart")]
pub struct TakoMultipart<'a>(pub MultipartFields<'a>);

impl<'a> TakoMultipart<'a> {
  #[inline]
  pub fn into_inner(self) -> MultipartFields<'a> {
    self.0
  }
}

impl<'a> FromRequest<'a> for TakoMultipart<'a> {
  type Error = MultipartError;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    futures_util::future::ready(Self::extract_multipart(req))
  }
}

impl<'a> TakoMultipart<'a> {
  fn extract_multipart(req: &'a mut Request) -> Result<TakoMultipart<'a>, MultipartError> {
    let content_type = req
      .headers()
      .get(CONTENT_TYPE)
      .ok_or(MultipartError::MissingContentType)?;

    let content_type_str = content_type
      .to_str()
      .map_err(|_| MultipartError::InvalidUtf8)?;

    let boundary = multer::parse_boundary(content_type_str)
      .map_err(|e| MultipartError::BoundaryParseError(e.to_string()))?;

    let cfg = MultipartConfig::lookup(req.extensions());
    let constraints = cfg.to_constraints();
    let body_stream = req.body_mut().into_data_stream();
    Ok(TakoMultipart(MultipartFields::new(
      Multipart::with_constraints(body_stream, boundary, constraints),
      cfg,
    )))
  }
}

/// A multipart body deserialized into `T`: text fields become strings and file fields are
/// read as `F`. Enforces [`BodyLimit`] and every [`MultipartConfig`] limit.
#[doc(alias = "typed_multipart")]
pub struct TakoTypedMultipart<'a, T, F> {
  pub data: T,
  _marker: core::marker::PhantomData<&'a F>,
}

impl<'a, T, F> FromRequest<'a> for TakoTypedMultipart<'a, T, F>
where
  T: DeserializeOwned + 'static,
  F: FromMultipartField + serde::Serialize + 'static,
{
  type Error = TypedMultipartError;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      let content_type = req
        .headers()
        .get(CONTENT_TYPE)
        .ok_or(TypedMultipartError::MissingContentType)?;

      let content_type_str = content_type
        .to_str()
        .map_err(|_| TypedMultipartError::InvalidUtf8)?;

      let boundary = multer::parse_boundary(content_type_str)
        .map_err(|e| TypedMultipartError::BoundaryParseError(e.to_string()))?;

      let mut cfg = MultipartConfig::lookup(req.extensions());
      if let Some(limit) = req
        .extensions()
        .get::<BodyLimit>()
        .copied()
        .unwrap_or_default()
        .0
      {
        cfg.total_size_limit = Some(
          cfg
            .total_size_limit
            .map_or(limit as u64, |configured| configured.min(limit as u64)),
        );
      }
      let constraints = cfg.to_constraints();
      let kept = Arc::<Kept>::default();
      let body = Counted::new(req, Arc::clone(&kept));
      let mut multipart = Multipart::with_constraints(body, boundary, constraints);
      let mut form = Object::default();
      let mut uploads = PendingUploads::default();
      let mut count: usize = 0;

      let limit = cfg.field_chunk_timeout;
      while let Some(field) = within(limit, multipart.next_field()).await? {
        count += 1;
        if let Some(max) = cfg.max_parts
          && count > max
        {
          return Err(TypedMultipartError::TooManyParts);
        }
        let part_ct = field.content_type().map(std::string::ToString::to_string);
        if !cfg.content_type_ok(part_ct.as_deref()) {
          return Err(TypedMultipartError::DisallowedContentType(
            part_ct.unwrap_or_default(),
          ));
        }

        let field_name = field
          .name()
          .ok_or_else(|| TypedMultipartError::FieldError("Field name missing".to_string()))?
          .to_owned();

        if field.file_name().is_some() {
          kept.begin(F::memory_limit(&cfg));
          let mut file_value = within(limit, F::from_field_with(field, &cfg)).await?;
          kept.end();

          let content = Content::of(&file_value)
            .map_err(|e| TypedMultipartError::DeserializationError(e.to_string()))?;
          uploads.insert(file_value.take_cleanup());
          form.insert(field_name, content);
        } else {
          kept.begin(u64::MAX);
          let field_bytes = within(limit, field.bytes()).await?;
          kept.end();

          let text =
            String::from_utf8(field_bytes.into()).map_err(|_| TypedMultipartError::InvalidUtf8)?;

          form.insert(field_name, Content::Json(Value::String(text)));
        }
      }

      let data = uploads
        .deserialize::<T>(Content::from(form))
        .map_err(|e| TypedMultipartError::DeserializationError(e.to_string()))?;

      Ok(Self {
        data,
        _marker: core::marker::PhantomData,
      })
    }
  }
}

/// Reads one field, or the next field's head, within the configured time.
async fn within<T, E: Into<anyhow::Error>>(
  limit: Option<Duration>,
  read: impl Future<Output = Result<T, E>>,
) -> Result<T, TypedMultipartError> {
  let read = match limit {
    Some(limit) => timeout(limit, read)
      .await
      .map_err(|()| TypedMultipartError::FieldError("multipart slow-read timeout".to_string()))?,
    None => read.await,
  };
  read.map_err(TypedMultipartError::from_field)
}

#[cfg(test)]
mod tests;
