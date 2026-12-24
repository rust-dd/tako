//! HTTP/1.1 (RFC 9112): request heads, body framing and response framing.

mod body;
mod request;
mod response;

pub use body::BodyDecoder;
pub use body::Decoded;
pub use request::RequestHead;
pub use request::parse_request;
pub use response::chunk_head;
pub use response::end_head;
pub use response::field;
pub use response::last_chunk;
pub use response::status_line;

/// Bounds on what one request may make the server buffer.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
  pub max_headers: usize,
  /// Request line plus header fields, in bytes.
  pub max_head_len: usize,
  /// One chunk-size line, extensions included.
  pub max_chunk_line: usize,
  /// All trailer fields of a chunked body together.
  pub max_trailers_len: usize,
}

impl Default for Limits {
  fn default() -> Self {
    Self {
      max_headers: 100,
      max_head_len: 64 << 10,
      max_chunk_line: 4096,
      max_trailers_len: 16 << 10,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
  Http10,
  Http11,
}

/// How a request's body is delimited (section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
  None,
  Length(u64),
  Chunked,
}

/// Why a request could not be read; each maps to the status the server should answer with,
/// after which it closes the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
  Malformed,
  TooLarge,
  UnsupportedCoding,
  Version,
}

impl Error {
  #[must_use]
  pub const fn status(self) -> u16 {
    match self {
      Self::Malformed => 400,
      Self::TooLarge => 431,
      Self::UnsupportedCoding => 501,
      Self::Version => 505,
    }
  }
}

/// Maximum number of header fields `parse_request` can accept, whatever the limits say.
pub(crate) const MAX_HEADERS: usize = 256;
