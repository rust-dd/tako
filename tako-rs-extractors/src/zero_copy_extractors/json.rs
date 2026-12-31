use serde::Serialize;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::is_json_content_type;
use tako_rs_core::extractors::json::Json;
use tako_rs_core::extractors::json::JsonError;
use tako_rs_core::responder::Responder;

use super::bytes::cached_body;

/// A JSON body as a `T` that may borrow from the collected body.
pub struct JsonBorrowed<'a, T>(pub T, std::marker::PhantomData<&'a ()>);

impl<'a, T> FromRequest<'a> for JsonBorrowed<'a, T>
where
  T: serde::Deserialize<'a>,
{
  type Error = JsonError;

  fn from_request(
    req: &'a mut tako_rs_core::types::Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      if !is_json_content_type(req.headers()) {
        return Err(JsonError::InvalidContentType);
      }
      let body = cached_body(req).await.map_err(JsonError::BodyReadError)?;
      let value = serde_json::from_slice::<T>(body)
        .map_err(|e| JsonError::DeserializationError(e.to_string()))?;

      Ok(JsonBorrowed(value, std::marker::PhantomData))
    }
  }
}

impl<T> Responder for JsonBorrowed<'_, T>
where
  T: Serialize,
{
  fn into_response(self) -> tako_rs_core::types::Response {
    Json(self.0).into_response()
  }
}
