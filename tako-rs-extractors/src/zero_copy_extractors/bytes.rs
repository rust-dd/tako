//! The collected request body, borrowed as `&Bytes` or `&[u8]`.

use bytes::Bytes;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::extractors::body::collect_body;
use tako_rs_core::types::Request;

/// The collected body in the request extensions; a newtype so a raw `Bytes` from other code
/// cannot collide with it.
#[derive(Clone)]
pub struct CachedRequestBody(pub Bytes);

/// The body, collected into [`CachedRequestBody`] by the first extractor that needs it.
pub struct BytesBorrowed<'a>(pub &'a Bytes);

pub use tako_rs_core::extractors::body::BodyReadError as BytesReadError;

/// Collects the body unless an extractor before this one has.
pub(super) async fn cached_body(req: &mut Request) -> Result<&Bytes, BytesReadError> {
  if req.extensions().get::<CachedRequestBody>().is_none() {
    let body = collect_body(req).await?;
    req.extensions_mut().insert(CachedRequestBody(body));
  }
  let cached = req.extensions().get::<CachedRequestBody>();
  Ok(&cached.expect("the body was cached above").0)
}

impl<'a> FromRequest<'a> for BytesBorrowed<'a> {
  type Error = BytesReadError;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move { cached_body(req).await.map(BytesBorrowed) }
  }
}

/// [`BytesBorrowed`] as a slice.
pub struct BodySliceBorrowed<'a>(pub &'a [u8]);

impl<'a> FromRequest<'a> for BodySliceBorrowed<'a> {
  type Error = BytesReadError;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move { Ok(BodySliceBorrowed(cached_body(req).await?)) }
  }
}
