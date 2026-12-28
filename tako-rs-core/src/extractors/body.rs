//! Bounded buffering shared by body-consuming extractors.

use std::future::poll_fn;
use std::pin::Pin;
use std::task::Poll;

use bytes::Bytes;
use bytes::BytesMut;
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::header::CONNECTION;
use http::header::RETRY_AFTER;
use http_body::Body;
use http_body_util::LengthLimitError;

use super::FromRequest;
use crate::body::TakoBody;
use crate::extractors::Entries;
use crate::extractors::Ready;
use crate::responder::Responder;
use crate::types::Request;
use crate::types::Response;

mod intake;
pub use intake::BodyPace;
#[doc(hidden)]
pub use intake::Intake;
#[doc(hidden)]
pub use intake::Terms;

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
#[non_exhaustive]
pub enum BodyReadError {
  /// The request exceeds the configured buffering limit.
  TooLarge,
  /// The transport could not supply the body.
  Read(String),
  /// A text extractor received invalid UTF-8.
  InvalidUtf8,
  /// The [memory budget](crate::budget) had no room left for the body; a retry may succeed.
  Overloaded,
  /// The body arrived slower than its [`BodyPace`].
  TooSlow,
}

impl BodyReadError {
  /// HTTP status associated with this rejection.
  pub fn status(&self) -> StatusCode {
    match self {
      Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
      Self::Read(_) | Self::InvalidUtf8 => StatusCode::BAD_REQUEST,
      Self::Overloaded => StatusCode::SERVICE_UNAVAILABLE,
      Self::TooSlow => StatusCode::REQUEST_TIMEOUT,
    }
  }

  /// Answers this rejection with `text`: with `Retry-After` when a retry may succeed, and
  /// closing an HTTP/1.1 connection whose client is too slow.
  pub fn respond(&self, text: impl Into<String>) -> Response {
    let mut response = (self.status(), text.into()).into_response();
    let headers = response.headers_mut();
    match self {
      Self::Overloaded => {
        headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
      }
      Self::TooSlow => {
        headers.insert(CONNECTION, HeaderValue::from_static("close"));
      }
      _ => {}
    }
    crate::responder::FrameworkGenerated::mark(response)
  }

  #[doc(hidden)]
  pub fn from_boxed(error: crate::types::BoxError) -> Self {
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
      Self::Overloaded => f.write_str("the server holds too many unfinished request bodies"),
      Self::TooSlow => f.write_str("request body arrived too slowly"),
    }
  }
}

impl std::error::Error for BodyReadError {}

impl Responder for BodyReadError {
  fn into_response(self) -> Response {
    self.respond(self.to_string())
  }
}

/// The `Content-Length` a request declares, when it is a single number.
#[doc(hidden)]
pub fn declared_length(headers: &http::HeaderMap) -> Option<u64> {
  headers
    .get(http::header::CONTENT_LENGTH)?
    .to_str()
    .ok()?
    .parse()
    .ok()
}

/// Frames shorter than this are copied into shared blocks.
const SMALL_FRAME: usize = 4 << 10;
/// A block is twice as large as the body so far, within these bounds.
const MIN_BLOCK: usize = 1 << 10;
const MAX_BLOCK: usize = 16 << 10;

/// Buffers a body under the router's limit, including chunked requests; a declared
/// `Content-Length` over the limit is rejected before any of the body is read.
pub fn collect_body(
  req: &mut Request,
) -> impl Future<Output = Result<Bytes, BodyReadError>> + Send + '_ {
  let limit = req
    .extensions()
    .get::<BodyLimit>()
    .copied()
    .unwrap_or_default();
  collect_up_to(req, limit.0)
}

/// [`collect_body`] with `limit` in place of the router's; `None` reads a body of any size.
pub fn collect_up_to(
  req: &mut Request,
  limit: Option<usize>,
) -> impl Future<Output = Result<Bytes, BodyReadError>> + Send + '_ {
  collect(req, limit, None)
}

/// [`collect_up_to`] for middleware: the body and its trailers stay in the request for what runs
/// next.
pub async fn buffer_body(req: &mut Request, limit: Option<usize>) -> Result<Bytes, BodyReadError> {
  let mut trailers = HeaderMap::new();
  let body = collect(req, limit, Some(&mut trailers)).await?;
  *req.body_mut() = if trailers.is_empty() {
    TakoBody::from(body.clone())
  } else {
    TakoBody::with_trailers(body.clone(), trailers)
  };
  Ok(body)
}

async fn collect(
  req: &mut Request,
  limit: Option<usize>,
  mut trailers: Option<&mut HeaderMap>,
) -> Result<Bytes, BodyReadError> {
  let limit = limit.unwrap_or(usize::MAX);
  if let Some(bytes) = req.body_mut().take_buffered() {
    return if bytes.len() > limit {
      Err(BodyReadError::TooLarge)
    } else {
      Ok(bytes)
    };
  }
  let declared = declared_length(req.headers()).unwrap_or(0);
  if declared > limit as u64 {
    return Err(BodyReadError::TooLarge);
  }
  let mut parts = Parts::new(declared as usize);
  // Boxed, as most bodies never wait and every handler's future would carry the room for it.
  let mut intake = None::<Box<Intake>>;
  loop {
    let frame = poll_fn(|cx| {
      if let Poll::Ready(frame) = Pin::new(req.body_mut()).poll_frame(cx) {
        return Poll::Ready(Ok(frame));
      }
      let intake = intake.get_or_insert_with(|| {
        let mut intake = Intake::new(Terms::of(req.extensions()));
        intake.receive(parts.len);
        Box::new(intake)
      });
      match intake.wait(cx, parts.held) {
        Ok(()) => Poll::Pending,
        Err(refused) => Poll::Ready(Err(refused)),
      }
    });
    let Some(frame) = frame.await? else {
      return Ok(parts.finish());
    };
    let data = match frame.map_err(BodyReadError::from_boxed)?.into_data() {
      Ok(data) => data,
      Err(frame) => {
        if let (Some(kept), Ok(sent)) = (&mut trailers, frame.into_trailers()) {
          kept.extend(sent);
        }
        continue;
      }
    };
    if data.len() > limit - parts.len {
      return Err(BodyReadError::TooLarge);
    }
    if let Some(intake) = &mut intake {
      intake.receive(data.len());
    }
    parts.push(data);
  }
}

/// Room for a whole body of declared length is taken once this fraction of it has arrived.
const PROOF: usize = 2;

/// A body's or a message's frames until it is whole. Small ones are copied into shared blocks:
/// kept apart, a body in tiny chunks costs a handle per frame and pins the buffers they were cut
/// from.
#[doc(hidden)]
#[derive(Default)]
pub struct Parts {
  /// The length the client declared, 0 if it did not. A body of several large frames is then
  /// copied as it arrives, into one buffer, while the bytes are still in the CPU's cache.
  declared: usize,
  one: BytesMut,
  whole: Vec<Bytes>,
  small: BytesMut,
  len: usize,
  /// Memory the parts take, which is more than `len` while a small block has room left.
  held: usize,
}

impl Parts {
  pub fn new(declared: usize) -> Self {
    Self {
      declared,
      ..Self::default()
    }
  }

  #[expect(
    clippy::len_without_is_empty,
    reason = "a buffer of parts, not a collection"
  )]
  pub fn len(&self) -> usize {
    self.len
  }

  /// How much of the declared length has not arrived.
  #[cfg(feature = "grpc")]
  pub(crate) fn missing(&self) -> usize {
    self.declared - self.len
  }

  #[cfg(feature = "grpc")]
  pub(crate) fn held(&self) -> usize {
    self.held
  }

  pub fn push(&mut self, data: Bytes) {
    self.len += data.len();
    let proven = self.len > SMALL_FRAME.max(data.len())
      && (self.declared / PROOF..=self.declared).contains(&self.len);
    if proven || self.one.capacity() > 0 {
      self.append(&data);
      return;
    }
    if data.len() < SMALL_FRAME && self.small.capacity() - self.small.len() >= data.len() {
      self.small.extend_from_slice(&data);
      return;
    }
    if !self.small.is_empty() {
      self.whole.push(self.small.split().freeze());
    }
    if data.len() < SMALL_FRAME {
      let block = (self.len * 2).clamp(MIN_BLOCK, MAX_BLOCK);
      self.held += block;
      self.small = BytesMut::with_capacity(block);
      self.small.extend_from_slice(&data);
    } else {
      self.held += data.len();
      self.whole.push(data);
    }
  }

  /// Adds `data` to the one buffer, after what came before it was made.
  fn append(&mut self, data: &[u8]) {
    if self.one.capacity() == 0 {
      self.one = BytesMut::with_capacity(self.declared);
      for part in self.whole.drain(..) {
        self.one.extend_from_slice(&part);
      }
      self.one.extend_from_slice(&std::mem::take(&mut self.small));
    }
    self.one.extend_from_slice(data);
    // What has not arrived is untouched memory, which costs nothing yet.
    self.held = self.one.len();
  }

  pub fn finish(mut self) -> Bytes {
    if !self.one.is_empty() {
      return self.one.freeze();
    }
    if !self.small.is_empty() {
      self.whole.push(self.small.freeze());
    }
    if self.whole.len() <= 1 {
      return self.whole.pop().unwrap_or_default();
    }
    let mut body = BytesMut::with_capacity(self.len);
    for part in self.whole {
      body.extend_from_slice(&part);
    }
    body.freeze()
  }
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
