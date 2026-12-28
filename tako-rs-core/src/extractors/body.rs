//! Bounded buffering shared by body-consuming extractors.

use bytes::Bytes;
use bytes::BytesMut;
use http::StatusCode;
use http_body_util::BodyExt;
use http_body_util::LengthLimitError;

use super::FromRequest;
use crate::extractors::Entries;
use crate::extractors::Ready;
use crate::responder::Responder;
use crate::types::Request;
use crate::types::Response;

/// Maximum buffered request size (default: 2 MiB); `None` disables this shared cap.
/// Extractor-specific limits still apply, and streaming extractors use their own policies.
#[derive(Clone, Copy, Debug)]
pub struct BodyLimit(pub Option<usize>);

impl Default for BodyLimit {
  fn default() -> Self {
    Self(Some(2 * 1024 * 1024))
  }
}

/// A typed failure while buffering a request body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BodyReadError {
  /// The request exceeds the configured buffering limit.
  TooLarge,
  /// The transport could not supply the body.
  Read(String),
  /// A text extractor received invalid UTF-8.
  InvalidUtf8,
}

impl BodyReadError {
  /// HTTP status associated with this rejection.
  pub fn status(&self) -> StatusCode {
    match self {
      Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
      Self::Read(_) | Self::InvalidUtf8 => StatusCode::BAD_REQUEST,
    }
  }

  pub(crate) fn from_boxed(error: crate::types::BoxError) -> Self {
    let mut source = Some(error.as_ref() as &(dyn std::error::Error + 'static));
    while let Some(error) = source {
      if error.is::<LengthLimitError>() {
        return Self::TooLarge;
      }
      source = error.source();
    }
    Self::Read(error.to_string())
  }
}

impl std::fmt::Display for BodyReadError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::TooLarge => f.write_str("request body exceeds the configured limit"),
      Self::Read(error) => write!(f, "failed to read request body: {error}"),
      Self::InvalidUtf8 => f.write_str("request body is not valid UTF-8"),
    }
  }
}

impl std::error::Error for BodyReadError {}

impl Responder for BodyReadError {
  fn into_response(self) -> Response {
    crate::responder::FrameworkGenerated::mark((self.status(), self.to_string()).into_response())
  }
}

/// The `Content-Length` a request declares, when it is a single number.
pub(crate) fn declared_length(headers: &http::HeaderMap) -> Option<u64> {
  headers
    .get(http::header::CONTENT_LENGTH)?
    .to_str()
    .ok()?
    .parse()
    .ok()
}

/// Frames shorter than this are copied into blocks of [`SMALL_BLOCK`] bytes.
const SMALL_FRAME: usize = 4 << 10;
const SMALL_BLOCK: usize = 16 << 10;

/// Buffers a body under the router's limit, including chunked requests; a declared
/// `Content-Length` over the limit is rejected before any of the body is read.
pub async fn collect_body(req: &mut Request) -> Result<Bytes, BodyReadError> {
  let limit = req
    .extensions()
    .get::<BodyLimit>()
    .copied()
    .unwrap_or_default();
  if let Some(bytes) = req.body_mut().take_buffered() {
    return match limit.0 {
      Some(limit) if bytes.len() > limit => Err(BodyReadError::TooLarge),
      _ => Ok(bytes),
    };
  }
  let declared = declared_length(req.headers());
  let limit = limit.0.unwrap_or(usize::MAX);
  if declared.is_some_and(|declared| declared > limit as u64) {
    return Err(BodyReadError::TooLarge);
  }
  let mut parts = Vec::new();
  // Small frames are copied into shared blocks: kept apart, a body in tiny chunks costs a handle
  // per frame and pins the buffers they were cut from.
  let mut small = BytesMut::new();
  let mut total = 0usize;
  while let Some(frame) = req.body_mut().frame().await {
    let Ok(data) = frame.map_err(BodyReadError::from_boxed)?.into_data() else {
      continue;
    };
    if data.len() > limit - total {
      return Err(BodyReadError::TooLarge);
    }
    total += data.len();
    if data.len() < SMALL_FRAME && small.capacity() - small.len() >= data.len() {
      small.extend_from_slice(&data);
      continue;
    }
    if !small.is_empty() {
      parts.push(small.split().freeze());
    }
    if data.len() < SMALL_FRAME {
      small = BytesMut::with_capacity(SMALL_BLOCK);
      small.extend_from_slice(&data);
    } else {
      parts.push(data);
    }
  }
  if !small.is_empty() {
    parts.push(small.freeze());
  }
  if parts.len() <= 1 {
    return Ok(parts.pop().unwrap_or_default());
  }
  let mut whole = BytesMut::with_capacity(total);
  for part in parts {
    whole.extend_from_slice(&part);
  }
  Ok(whole.freeze())
}

impl<'a> FromRequest<'a> for Bytes {
  type Error = BodyReadError;
  const ENTRIES: Entries = Entries::BODY_LIMIT;
  const READY: Ready = Ready::IfBuffered;

  fn from_request(
    req: &'a mut Request,
  ) -> impl Future<Output = Result<Self, Self::Error>> + Send + 'a {
    collect_body(req)
  }
}

impl<'a> FromRequest<'a> for String {
  type Error = BodyReadError;
  const ENTRIES: Entries = Entries::BODY_LIMIT;
  const READY: Ready = Ready::IfBuffered;

  async fn from_request(req: &'a mut Request) -> Result<Self, Self::Error> {
    String::from_utf8(collect_body(req).await?.to_vec()).map_err(|_| BodyReadError::InvalidUtf8)
  }
}

impl<'a> FromRequest<'a> for Request {
  type Error = std::convert::Infallible;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl Future<Output = Result<Self, Self::Error>> + Send + 'a {
    std::future::ready(Ok(std::mem::take(req)))
  }
}
