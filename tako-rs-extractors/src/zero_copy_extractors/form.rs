//! A form body deserialized into a `T` that borrows from the collected body.

use tako_rs_core::extractors::FromRequest;

use super::bytes::cached_body;
use crate::form;
use crate::form::FormError;
use crate::media_type;

/// An `application/x-www-form-urlencoded` body as a `T` that may borrow from the collected body.
pub struct FormBorrowed<'a, T>(pub T, std::marker::PhantomData<&'a ()>);

impl<'a, T> FromRequest<'a> for FormBorrowed<'a, T>
where
  T: serde::Deserialize<'a>,
{
  type Error = FormError;

  fn from_request(
    req: &'a mut tako_rs_core::types::Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      if !media_type::declared(req.headers(), &["application/x-www-form-urlencoded"]) {
        return Err(FormError::InvalidContentType);
      }

      let body = cached_body(req).await.map_err(FormError::BodyReadError)?;
      let value = form::parse::<T>(body)?;

      Ok(FormBorrowed(value, std::marker::PhantomData))
    }
  }
}
