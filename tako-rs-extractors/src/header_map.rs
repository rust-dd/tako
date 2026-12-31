//! An owned copy of the request headers; `HeaderMapBorrowed` in `zero_copy_extractors`
//! borrows them instead.
//!
//! # Examples
//!
//! ```rust
//! use tako::extractors::header_map::HeaderMap;
//! use tako::types::Request;
//!
//! async fn handle_headers(HeaderMap(headers): HeaderMap) {
//!     // Check for specific headers
//!     if let Some(user_agent) = headers.get("user-agent") {
//!         println!("User-Agent: {:?}", user_agent);
//!     }
//!
//!     // Iterate over all headers
//!     for (name, value) in headers.iter() {
//!         println!("{}: {:?}", name, value);
//!     }
//! }
//! ```

use std::convert::Infallible;

use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::Ready;

/// The request headers, cloned.
///
/// # Examples
///
/// ```rust
/// use tako::extractors::header_map::HeaderMap;
/// use tako::types::Request;
///
/// async fn handler(HeaderMap(headers): HeaderMap) {
///     // Get authorization header
///     if let Some(auth) = headers.get("authorization") {
///         if let Ok(auth_str) = auth.to_str() {
///             println!("Authorization: {}", auth_str);
///         }
///     }
///
///     // Check content type
///     if let Some(content_type) = headers.get("content-type") {
///         println!("Content-Type: {:?}", content_type);
///     }
/// }
/// ```
#[doc(alias = "headers")]
#[derive(Clone)]
pub struct HeaderMap(pub http::HeaderMap);

tako_rs_core::head_extractor! {
  impl<'a> HeaderMap {
    type Error = Infallible;
    const ENTRIES: Entries = Entries::NONE;
    const READY: Ready = Ready::Always;
    |head| Ok(Self(head.headers.clone()))
  }
}
