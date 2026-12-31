//! Decoded fields and the request rules HTTP/2 and HTTP/3 share (RFC 9113, section 8; RFC 9114,
//! section 4).

use bytes::Bytes;
use http::HeaderMap;
use http::Method;
use http::Uri;

mod field;
mod section;

pub(crate) use field::Entry;
pub(crate) use field::Name;
pub use section::Section;
pub(crate) use section::content_length;

/// One request: what its pseudo-header fields say, and its regular fields.
#[derive(Debug)]
pub struct RequestHead {
  pub method: Method,
  pub uri: Uri,
  /// Set by an extended CONNECT (RFC 8441, RFC 9220).
  pub protocol: Option<Bytes>,
  /// Cookie crumbs are joined into one field, which comes last.
  pub headers: HeaderMap,
}

/// A request or its trailers are malformed: HTTP/2 resets the stream with `PROTOCOL_ERROR`,
/// HTTP/3 with `H3_MESSAGE_ERROR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed;
