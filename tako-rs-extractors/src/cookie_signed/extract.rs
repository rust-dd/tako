use cookie::Key;
use http::HeaderMap;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::Ready;

use crate::cookie_signed::CookieSigned;
use crate::cookie_signed::CookieSignedError;
use crate::cookie_signed::KeyRing;

impl CookieSigned {
  fn extract(
    headers: &HeaderMap,
    extensions: &http::Extensions,
  ) -> Result<Self, CookieSignedError> {
    if let Some(ring) = extensions.get::<KeyRing>() {
      return Ok(Self::from_headers_with_ring(headers, ring.clone()));
    }
    let key = extensions
      .get::<Key>()
      .ok_or(CookieSignedError::MissingKey)?;
    Ok(Self::from_headers(headers, key.clone()))
  }
}

tako_rs_core::head_extractor! {
  impl<'a> CookieSigned {
    type Error = CookieSignedError;
    const ENTRIES: Entries = Entries::NONE;
    const READY: Ready = Ready::Always;
    |head| Self::extract(head.headers, head.extensions)
  }
}
