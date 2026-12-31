use std::future::Future;
use std::time::Duration;

use http::header::CONTENT_TYPE;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::Ready;
use tako_rs_core::extractors::body::BodyLimit;
use tako_rs_core::extractors::body::BodyReadError;
use tako_rs_core::extractors::body::Intake;
use tako_rs_core::extractors::body::Terms;
use tako_rs_core::extractors::body::declared_length;
use tako_rs_core::types::Request;

use super::FromMultipartField;
use super::MultipartConfig;
use super::MultipartError;
use super::MultipartFields;
use super::TypedMultipartError;
use super::cleanup::PendingUploads;
use super::content::Content;
use super::content::Object;
use super::head::delimiter;
use super::reader::Reader;
use super::runtime::timeout;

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
pub struct TakoMultipart(pub MultipartFields);

impl TakoMultipart {
  #[inline]
  pub fn into_inner(self) -> MultipartFields {
    self.0
  }
}

impl<'a> FromRequest<'a> for TakoMultipart {
  type Error = MultipartError;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    let config = MultipartConfig::lookup(req.extensions());
    futures_util::future::ready(fields(req, config, None).map(Self))
  }
}

/// Takes the body out of the request; an `intake` counts what is kept of it.
fn fields(
  req: &mut Request,
  config: MultipartConfig,
  intake: Option<Intake>,
) -> Result<MultipartFields, MultipartError> {
  let content_type = req
    .headers()
    .get(CONTENT_TYPE)
    .ok_or(MultipartError::MissingContentType)?
    .to_str()
    .map_err(|_| MultipartError::InvalidUtf8)?;
  let delimiter = delimiter(content_type)
    .map_err(|error| MultipartError::BoundaryParseError(error.to_owned()))?;
  let declared = declared_length(req.headers());
  let body = std::mem::take(req.body_mut());
  let reader = Reader::new(body, declared, delimiter, &config, intake);
  Ok(MultipartFields::new(reader, config))
}

/// A multipart body deserialized into `T`: text fields become strings and file fields are
/// read as `F`. Enforces [`BodyLimit`] and every [`MultipartConfig`] limit.
#[doc(alias = "typed_multipart")]
pub struct TakoTypedMultipart<T, F> {
  pub data: T,
  _marker: core::marker::PhantomData<fn() -> F>,
}

tako_rs_core::validate_inner!(TakoTypedMultipart<T, F>, data);

impl<'a, T, F> FromRequest<'a> for TakoTypedMultipart<T, F>
where
  T: DeserializeOwned + 'static,
  F: FromMultipartField + 'static,
{
  type Error = TypedMultipartError;

  async fn from_request(req: &'a mut Request) -> Result<Self, Self::Error> {
    let mut config = MultipartConfig::lookup(req.extensions());
    let limit = req.extensions().get::<BodyLimit>().copied();
    if let Some(limit) = limit.unwrap_or_default().0 {
      let configured = config.total_size_limit.unwrap_or(u64::MAX);
      config.total_size_limit = Some(configured.min(limit as u64));
    }
    let limit = config.field_timeout;
    let intake = Intake::new(Terms::of(req.extensions()));
    let mut fields = fields(req, config, Some(intake))?;
    let mut form = Object::default();
    let mut uploads = PendingUploads::default();

    while let Some(mut field) = within(limit, fields.next_field()).await? {
      let name = field
        .take_name()
        .ok_or_else(|| TypedMultipartError::FieldError("Field name missing".to_string()))?;
      if field.file_name().is_some() {
        field.keeps(F::memory_limit(field.config()));
        let mut file = within(limit, F::from_field(field)).await?;
        let content = Content::of(&file)
          .map_err(|error| TypedMultipartError::DeserializationError(error.to_string()))?;
        uploads.insert(file.take_cleanup());
        form.insert(name, content);
      } else {
        field.keeps(u64::MAX);
        let data = within(limit, field.bytes()).await?;
        let text = String::from_utf8(data.into()).map_err(|_| TypedMultipartError::InvalidUtf8)?;
        form.insert(name, Content::Json(Value::String(text)));
      }
      fields.kept();
    }

    let data = uploads
      .deserialize::<T>(Content::from(form))
      .map_err(|error| TypedMultipartError::DeserializationError(error.to_string()))?;
    Ok(Self {
      data,
      _marker: core::marker::PhantomData,
    })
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
      .map_err(|()| TypedMultipartError::Refused(BodyReadError::TooSlow))?,
    None => read.await,
  };
  read.map_err(TypedMultipartError::from_field)
}

#[cfg(test)]
mod tests;
