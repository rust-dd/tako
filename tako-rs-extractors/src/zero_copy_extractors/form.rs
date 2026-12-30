//! A form body deserialized into a `T` that borrows from the collected body.

use bytes::Bytes;
use http::StatusCode;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::body::collect_body;
use tako_rs_core::responder::Responder;

use crate::urlencoded;

/// An `application/x-www-form-urlencoded` body as a `T` that may borrow from the collected body.
pub struct FormBorrowed<'a, T>(pub T, std::marker::PhantomData<&'a ()>);

/// Rejection of [`FormBorrowed`].
#[derive(Debug)]
#[non_exhaustive]
pub enum FormBorrowedError {
  InvalidContentType,
  BodyReadError(tako_rs_core::extractors::body::BodyReadError),
  InvalidUtf8,
  DeserializationError(String),
}

impl std::fmt::Display for FormBorrowedError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::InvalidContentType => {
        f.write_str("invalid content type; expected application/x-www-form-urlencoded")
      }
      Self::BodyReadError(error) => write!(f, "failed to read request body: {error}"),
      Self::InvalidUtf8 => f.write_str("request body contains invalid UTF-8"),
      Self::DeserializationError(error) => write!(f, "failed to deserialize form: {error}"),
    }
  }
}

impl std::error::Error for FormBorrowedError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::BodyReadError(error) => Some(error),
      _ => None,
    }
  }
}

impl Responder for FormBorrowedError {
  fn into_response(self) -> tako_rs_core::types::Response {
    let message = self.to_string();
    tako_rs_core::responder::FrameworkGenerated::mark(match self {
      Self::BodyReadError(error) => error.respond(message),
      _ => (StatusCode::BAD_REQUEST, message).into_response(),
    })
  }
}

impl<'a, T> FromRequest<'a> for FormBorrowed<'a, T>
where
  T: serde::Deserialize<'a>,
{
  type Error = FormBorrowedError;

  fn from_request(
    req: &'a mut tako_rs_core::types::Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      use crate::zero_copy_extractors::bytes::CachedRequestBody;

      let ct = req
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
      if !ct.starts_with("application/x-www-form-urlencoded") {
        return Err(FormBorrowedError::InvalidContentType);
      }

      if req.extensions().get::<CachedRequestBody>().is_none() {
        let buf = collect_body(req)
          .await
          .map_err(FormBorrowedError::BodyReadError)?;
        req.extensions_mut().insert(CachedRequestBody(buf));
      }

      let body_bytes: &'a Bytes = &req
        .extensions()
        .get::<CachedRequestBody>()
        .expect("body bytes must be present in request extensions")
        .0;

      let text = std::str::from_utf8(body_bytes).map_err(|_| FormBorrowedError::InvalidUtf8)?;
      let value = urlencoded::from_str::<T>(text)
        .map_err(|e| FormBorrowedError::DeserializationError(e.to_string()))?;

      Ok(FormBorrowed(value, std::marker::PhantomData))
    }
  }
}
