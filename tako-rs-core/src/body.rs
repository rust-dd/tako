//! [`TakoBody`], the body of every request and response.
//!
//! # Examples
//!
//! ```rust
//! use tako::body::TakoBody;
//! use bytes::Bytes;
//! use futures_util::stream;
//!
//! // Create empty body
//! let empty = TakoBody::empty();
//!
//! // Create from string
//! let text_body = TakoBody::from("Hello, World!");
//!
//! // Create from bytes
//! let bytes_body = TakoBody::from(Bytes::from("Binary data"));
//!
//! // Create from stream
//! let stream_data = stream::iter(vec![
//!     Ok::<_, std::io::Error>(Bytes::from("chunk1")),
//!     Ok(Bytes::from("chunk2")),
//! ]);
//! let stream_body = TakoBody::from_stream(stream_data);
//! ```

use std::convert::Infallible;
use std::fmt::Debug;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use bytes::Bytes;
use futures_util::Stream;
use futures_util::TryStream;
use futures_util::TryStreamExt;
use http_body::Body;
use http_body::Frame;
use http_body::SizeHint;
use http_body_util::BodyExt;
use http_body_util::Empty;
use http_body_util::Full;
use http_body_util::StreamBody;

use crate::file_io::FileByteStream;
use crate::types::BoxBody;
use crate::types::BoxError;

mod channel;
mod shared;
mod watched;

pub use channel::BodyAborted;
pub use channel::BodySender;
#[doc(hidden)]
pub use shared::SharedBuf;
pub use watched::BodyEnd;
pub use watched::BodyOutcome;

/// `Full`, `Empty`, connection-fed request bodies and data followed by trailers are stored
/// unboxed; any other body is boxed.
enum BodyInner {
  Full(Full<Bytes>),
  /// A `Vec` or `String`, which the connection copies out; a `Bytes` of one with spare
  /// capacity would allocate a shared header.
  Owned(Vec<u8>),
  Empty(Empty<Bytes>),
  Trailed(Option<Bytes>, Option<http::HeaderMap>),
  Channel(channel::Receiver),
  File(FileByteStream),
  Boxed(BoxBody),
  Watched(Box<watched::Watched>),
}

/// Request and response body; buffered, empty and incoming bodies are not boxed.
///
/// # Examples
///
/// ```rust
/// use tako::body::TakoBody;
/// use http_body_util::Full;
/// use bytes::Bytes;
///
/// // Static content
/// let static_body = TakoBody::from("Static response");
///
/// // Dynamic content
/// let dynamic = format!("User count: {}", 42);
/// let dynamic_body = TakoBody::from(dynamic);
///
/// // Binary data
/// let binary_data = vec![0u8, 1, 2, 3, 4];
/// let binary_body = TakoBody::from(binary_data);
///
/// // Empty response
/// let empty_body = TakoBody::empty();
/// ```
pub struct TakoBody(BodyInner);

impl std::fmt::Debug for TakoBody {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("TakoBody").finish_non_exhaustive()
  }
}

impl TakoBody {
  /// Whether the body is buffered and cannot contain trailers.
  pub(crate) fn is_buffered(&self) -> bool {
    matches!(
      self.0,
      BodyInner::Full(_) | BodyInner::Owned(_) | BodyInner::Empty(_)
    )
  }

  /// The bytes of a buffered body, which is left empty.
  #[doc(hidden)]
  pub fn take_buffered(&mut self) -> Option<Bytes> {
    if !self.is_buffered() {
      return None;
    }
    std::mem::take(self).into_full_bytes()
  }

  /// The bytes of a body built from a `Vec` or `String`, for a connection to copy out.
  #[doc(hidden)]
  pub fn into_owned(self) -> Result<Vec<u8>, Self> {
    match self.0 {
      BodyInner::Owned(data) => Ok(data),
      inner => Err(Self(inner)),
    }
  }

  /// The frames of a `Full` or [`with_trailers`](Self::with_trailers) body, which a connection
  /// sends at once; any other body comes back.
  #[cfg(feature = "http2")]
  pub(crate) fn into_in_memory(self) -> Result<InMemory, Self> {
    match self.0 {
      BodyInner::Full(_) => Ok(InMemory::Data(self.into_full_bytes().unwrap_or_default())),
      BodyInner::Trailed(data, trailers) => Ok(InMemory::Trailed(data, trailers)),
      inner => Err(Self(inner)),
    }
  }

  /// The trailers of a [`with_trailers`](Self::with_trailers) body not yet sent.
  pub(crate) fn trailers_mut(&mut self) -> Option<&mut http::HeaderMap> {
    match &mut self.0 {
      BodyInner::Trailed(_, trailers) => trailers.as_mut(),
      _ => None,
    }
  }

  /// Returns bytes only for an already buffered body, without polling a stream.
  pub(crate) fn into_full_bytes(self) -> Option<Bytes> {
    match self.0 {
      BodyInner::Full(mut body) => {
        let waker = std::task::Waker::noop();
        let mut context = Context::from_waker(waker);
        match Pin::new(&mut body).poll_frame(&mut context) {
          Poll::Ready(Some(Ok(frame))) => frame.into_data().ok(),
          _ => Some(Bytes::new()),
        }
      }
      BodyInner::Owned(data) => Some(Bytes::from(data)),
      BodyInner::Empty(_) => Some(Bytes::new()),
      _ => None,
    }
  }

  /// Boxes any `Body`; prefer [`full`](Self::full) or [`empty`](Self::empty) where they fit.
  #[inline]
  pub fn new<B>(body: B) -> Self
  where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
  {
    Self(BodyInner::Boxed(
      body.map_err(std::convert::Into::into).boxed_unsync(),
    ))
  }

  /// Creates a body from a `Full<Bytes>` **without heap-boxing**.
  #[inline]
  pub fn full(body: Full<Bytes>) -> Self {
    Self(BodyInner::Full(body))
  }

  /// A request body the connection feeds as frames arrive, **without heap-boxing**.
  #[doc(hidden)]
  #[must_use]
  pub fn channel() -> (BodySender, Self) {
    let (sender, receiver) = channel::channel();
    (sender, Self(BodyInner::Channel(receiver)))
  }

  /// Creates a body from a stream of byte results.
  #[inline]
  pub fn from_stream<S, E>(stream: S) -> Self
  where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Into<BoxError> + Debug + 'static,
  {
    let stream = stream.map_err(Into::into).map_ok(http_body::Frame::data);
    let body = StreamBody::new(stream).boxed_unsync();
    Self(BodyInner::Boxed(body))
  }

  /// The chunks of a file, which a connection may send without reading them.
  pub(crate) fn file(chunks: FileByteStream) -> Self {
    Self(BodyInner::File(chunks))
  }

  /// The bytes left of a file that a connection can send itself.
  pub(crate) fn unsent_file(&self) -> Option<u64> {
    match &self.0 {
      BodyInner::File(chunks) => chunks.sendable(),
      BodyInner::Watched(watched) => watched.body.unsent_file(),
      _ => None,
    }
  }

  /// Has `send` take up to `max` bytes of a file: it gets the file, where that stands and how
  /// much to send. `None` when they have to be read.
  pub(crate) fn poll_send_file(
    &mut self,
    max: usize,
    send: impl FnOnce(&std::fs::File, u64, usize) -> Poll<Option<usize>>,
  ) -> Poll<Option<usize>> {
    match &mut self.0 {
      BodyInner::File(chunks) => chunks.poll_send(max, send),
      BodyInner::Watched(watched) => watched.poll_send_file(max, send),
      _ => Poll::Ready(None),
    }
  }

  /// The data size of a body already in memory, without its trailers; `None` for a stream.
  pub fn buffered_len(&self) -> Option<u64> {
    match &self.0 {
      BodyInner::Full(_) | BodyInner::Owned(_) | BodyInner::Empty(_) => self.size_hint().exact(),
      BodyInner::Trailed(data, _) => Some(data.as_ref().map_or(0, |data| data.len() as u64)),
      _ => None,
    }
  }

  /// Calls `report` once when this body ends: when a connection took the last of it, when it
  /// failed, or when it is dropped before. A body in memory reports at once.
  ///
  /// The last bytes may still be on their way to the client. A middleware sees the body as it is
  /// at its place in the chain, so one outside compression counts the compressed bytes.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::body::{BodyOutcome, TakoBody};
  ///
  /// let stream = futures_util::stream::iter([Ok::<_, std::io::Error>("a line\n".into())]);
  /// let body = TakoBody::from_stream(stream).on_end(|end| {
  ///     if end.outcome != BodyOutcome::Complete {
  ///         println!("cut after {} bytes", end.bytes);
  ///     }
  /// });
  /// # drop(body);
  /// ```
  #[must_use]
  pub fn on_end(self, report: impl FnOnce(BodyEnd) + Send + 'static) -> Self {
    let empty = || self.is_end_stream().then_some(0);
    if let Some(bytes) = self.buffered_len().or_else(empty) {
      report(BodyEnd {
        bytes,
        outcome: BodyOutcome::Complete,
      });
      return self;
    }
    Self(BodyInner::Watched(Box::new(watched::Watched::new(
      self, report,
    ))))
  }

  /// Creates a body from a stream of HTTP frames.
  #[inline]
  pub fn from_try_stream<S, E>(stream: S) -> Self
  where
    S: TryStream<Ok = Frame<Bytes>, Error = E> + Send + 'static,
    E: Into<BoxError> + 'static,
  {
    let body = StreamBody::new(stream.map_err(Into::into)).boxed_unsync();
    Self(BodyInner::Boxed(body))
  }

  /// One data frame followed by trailers, **without heap-boxing**. Its length stays unknown so
  /// HTTP/1.1 sends it chunked, the only framing that carries trailers.
  #[must_use]
  pub fn with_trailers(data: Bytes, trailers: http::HeaderMap) -> Self {
    Self(BodyInner::Trailed(Some(data), Some(trailers)))
  }

  /// Creates an empty body with no content **without heap-boxing**.
  #[inline]
  #[must_use]
  pub fn empty() -> Self {
    Self(BodyInner::Empty(Empty::new()))
  }
}

/// The frames of a body already in memory.
#[cfg(feature = "http2")]
pub(crate) enum InMemory {
  Data(Bytes),
  Trailed(Option<Bytes>, Option<http::HeaderMap>),
}

impl Default for TakoBody {
  fn default() -> Self {
    Self::empty()
  }
}

impl From<()> for TakoBody {
  fn from((): ()) -> Self {
    Self::empty()
  }
}

impl From<&str> for TakoBody {
  fn from(buf: &str) -> Self {
    Self(BodyInner::Owned(buf.as_bytes().to_vec()))
  }
}

impl From<String> for TakoBody {
  fn from(buf: String) -> Self {
    Self(BodyInner::Owned(buf.into_bytes()))
  }
}

impl From<Vec<u8>> for TakoBody {
  fn from(buf: Vec<u8>) -> Self {
    Self(BodyInner::Owned(buf))
  }
}

impl From<Bytes> for TakoBody {
  fn from(buf: Bytes) -> Self {
    Self::full(Full::from(buf))
  }
}

/// Converts an `Infallible` poll result into a `BoxError` poll result at zero cost.
#[inline]
fn map_infallible_frame(
  poll: Poll<Option<Result<Frame<Bytes>, Infallible>>>,
) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
  poll.map(|opt| opt.map(|res| res.map_err(|e| match e {})))
}

impl Body for TakoBody {
  type Data = Bytes;
  type Error = BoxError;

  #[inline]
  fn poll_frame(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
    // All variants are Unpin, so get_mut is safe.
    match &mut self.get_mut().0 {
      BodyInner::Full(body) => map_infallible_frame(Pin::new(body).poll_frame(cx)),
      BodyInner::Owned(data) if data.is_empty() => Poll::Ready(None),
      BodyInner::Owned(data) => {
        Poll::Ready(Some(Ok(Frame::data(Bytes::from(std::mem::take(data))))))
      }
      BodyInner::Empty(body) => map_infallible_frame(Pin::new(body).poll_frame(cx)),
      BodyInner::Trailed(data, trailers) => Poll::Ready(
        data
          .take()
          .map(Frame::data)
          .or_else(|| trailers.take().map(Frame::trailers))
          .map(Ok),
      ),
      BodyInner::Channel(body) => body.poll_frame(cx),
      BodyInner::File(chunks) => Pin::new(chunks)
        .poll_next(cx)
        .map(|chunk| chunk.map(|chunk| chunk.map(Frame::data).map_err(Into::into))),
      BodyInner::Boxed(body) => Pin::new(body).poll_frame(cx),
      BodyInner::Watched(watched) => watched.poll_frame(cx),
    }
  }

  #[inline]
  fn size_hint(&self) -> SizeHint {
    match &self.0 {
      BodyInner::Full(body) => body.size_hint(),
      BodyInner::Owned(data) => SizeHint::with_exact(data.len() as u64),
      BodyInner::Empty(body) => body.size_hint(),
      BodyInner::Trailed(data, _) => {
        let mut hint = SizeHint::new();
        hint.set_lower(data.as_ref().map_or(0, |data| data.len() as u64));
        hint
      }
      // Known for a file, but middleware takes a known length as leave to collect the body.
      BodyInner::Channel(_) | BodyInner::File(_) => SizeHint::new(),
      BodyInner::Boxed(body) => body.size_hint(),
      BodyInner::Watched(watched) => watched.body.size_hint(),
    }
  }

  #[inline]
  fn is_end_stream(&self) -> bool {
    match &self.0 {
      BodyInner::Full(body) => body.is_end_stream(),
      BodyInner::Owned(data) => data.is_empty(),
      BodyInner::Empty(body) => body.is_end_stream(),
      BodyInner::Trailed(data, trailers) => data.is_none() && trailers.is_none(),
      BodyInner::Channel(body) => body.is_end_stream(),
      BodyInner::File(_) => false,
      BodyInner::Boxed(body) => body.is_end_stream(),
      BodyInner::Watched(watched) => watched.body.is_end_stream(),
    }
  }
}
