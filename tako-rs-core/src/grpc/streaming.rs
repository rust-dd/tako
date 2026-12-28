//! A reply starts as soon as the handler returns, while the request body is
//! still open, so a bidirectional handler reads and writes concurrently.

use std::convert::Infallible;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use bytes::Bytes;
use bytes::BytesMut;
use futures_util::Stream;
use http::HeaderMap;
use http_body::Body;
use http_body::Frame;
use prost::Message;

use super::GrpcError;
use super::framing::FrameDecoder;
use super::framing::encode_into;
use super::message::is_grpc_content_type;
use super::metadata;
use super::status::GRPC_CONTENT_TYPE;
use super::status::GrpcStatus;
use super::timeout::DeadlineTimer;
use super::timeout::GrpcDeadline;
use crate::body::TakoBody;
use crate::extractors::FromRequest;
use crate::extractors::Ready;
use crate::extractors::body::Intake;
use crate::extractors::body::Terms;
use crate::responder::Responder;
use crate::responder::new_response;
use crate::types::Request;
use crate::types::Response;

/// Server-streaming reply. The call ends with `grpc-status: 0`, the first `Err` item's
/// status (later items are dropped), or `DeadlineExceeded` once the deadline passes. An `Err`
/// with [`GrpcStatus::ok`] ends a successful call with trailing metadata.
pub struct GrpcServerStream<S, T>
where
  S: Stream<Item = Result<T, GrpcStatus>> + Send + 'static,
  T: Message + Send + 'static,
{
  pub stream: S,
  /// Sent as response headers.
  pub initial_metadata: HeaderMap,
  pub deadline: Option<GrpcDeadline>,
}

impl<S, T> GrpcServerStream<S, T>
where
  S: Stream<Item = Result<T, GrpcStatus>> + Send + 'static,
  T: Message + Send + 'static,
{
  pub fn new(stream: S) -> Self {
    Self {
      stream,
      initial_metadata: HeaderMap::new(),
      deadline: None,
    }
  }

  /// Initial metadata, sent as response headers. Names the protocol sets itself are left out.
  pub fn with_metadata(mut self, headers: HeaderMap) -> Self {
    self.initial_metadata = metadata::custom(headers);
    self
  }

  /// Ends the call with `DeadlineExceeded` at `deadline`, typically the client's
  /// `grpc-timeout` taken as an `Option<GrpcDeadline>` extractor.
  pub fn with_deadline(mut self, deadline: impl Into<Option<GrpcDeadline>>) -> Self {
    self.deadline = deadline.into();
    self
  }
}

impl<S, T> Responder for GrpcServerStream<S, T>
where
  S: Stream<Item = Result<T, GrpcStatus>> + Send + 'static,
  T: Message + Send + 'static,
{
  fn into_response(self) -> Response {
    let body = GrpcStreamBody::new(self.stream, self.deadline);
    let mut resp = new_response(TakoBody::new(body));
    let headers = resp.headers_mut();
    headers.insert(http::header::CONTENT_TYPE, GRPC_CONTENT_TYPE);
    metadata::append(headers, self.initial_metadata);
    resp
  }
}

/// Ready messages share one DATA frame up to this size, as in tonic: `h2` clients close the
/// connection when too many small frames wait unread.
pub(super) const BATCH_LIMIT: usize = 32 * 1024;

/// DATA frames carrying the messages, then exactly one trailers frame with `grpc-status`.
struct GrpcStreamBody<S> {
  /// `None` once the call has ended.
  stream: Option<Pin<Box<S>>>,
  deadline: Option<DeadlineTimer>,
  buffer: BytesMut,
  /// Final status, sent after the messages already batched.
  status: Option<GrpcStatus>,
}

impl<S> GrpcStreamBody<S> {
  fn new(stream: S, deadline: Option<GrpcDeadline>) -> Self {
    Self {
      stream: Some(Box::pin(stream)),
      deadline: deadline.map(DeadlineTimer::new),
      buffer: BytesMut::new(),
      status: None,
    }
  }

  fn end(&mut self, status: GrpcStatus) {
    self.stream = None;
    self.deadline = None;
    self.status = Some(status);
  }
}

impl<S, T> Body for GrpcStreamBody<S>
where
  S: Stream<Item = Result<T, GrpcStatus>>,
  T: Message,
{
  type Data = Bytes;
  type Error = Infallible;

  fn poll_frame(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
    let this = self.get_mut();
    if let Some(deadline) = this.deadline.as_mut()
      && deadline.poll_elapsed(cx).is_ready()
    {
      this.end(GrpcStatus::deadline_exceeded());
    }
    while let Some(stream) = this.stream.as_mut()
      && this.buffer.len() < BATCH_LIMIT
    {
      match stream.as_mut().poll_next(cx) {
        Poll::Ready(Some(Ok(message))) => encode_into(&message, &mut this.buffer),
        Poll::Ready(Some(Err(status))) => this.end(status),
        Poll::Ready(None) => this.end(GrpcStatus::ok()),
        Poll::Pending => break,
      }
    }
    if !this.buffer.is_empty() {
      return Poll::Ready(Some(Ok(Frame::data(this.buffer.split().freeze()))));
    }
    match this.status.take() {
      Some(status) => Poll::Ready(Some(Ok(Frame::trailers(status.into_trailers())))),
      None if this.stream.is_none() => Poll::Ready(None),
      None => Poll::Pending,
    }
  }

  fn is_end_stream(&self) -> bool {
    self.stream.is_none() && self.status.is_none() && self.buffer.is_empty()
  }
}

/// Client-streaming request: yields messages as they arrive, each at most
/// [`MAX_GRPC_MESSAGE_SIZE`](super::MAX_GRPC_MESSAGE_SIZE), and ends after the first error.
pub struct GrpcClientStream<T: Message + Default + Send + 'static> {
  pub stream: Pin<Box<dyn Stream<Item = Result<T, GrpcError>> + Send>>,
}

impl<'a, T> FromRequest<'a> for GrpcClientStream<T>
where
  T: Message + Default + Send + 'static,
{
  type Error = GrpcError;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    let stream = is_grpc_content_type(req).then(|| {
      // A client may pause between messages for as long as it likes.
      let intake = Intake::new(Terms::of(req.extensions()).unpaced());
      let body = std::mem::take(req.body_mut());
      GrpcClientStream {
        stream: Box::pin(FrameDecoder::<T>::new(body).watched(intake)),
      }
    });
    futures_util::future::ready(stream.ok_or(GrpcError::InvalidContentType))
  }
}

impl<T: Message + Default + Send + 'static> Stream for GrpcClientStream<T> {
  type Item = Result<T, GrpcError>;

  fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    self.get_mut().stream.as_mut().poll_next(cx)
  }
}

/// Bidirectional call: reads `Req` like a [`GrpcClientStream`] and fixes the `Resp` type,
/// so [`respond`](Self::respond) infers the reply stream.
pub struct GrpcBidi<Req, Resp>
where
  Req: Message + Default + Send + 'static,
  Resp: Message + Send + 'static,
{
  pub inbound: GrpcClientStream<Req>,
  _phantom: PhantomData<Resp>,
}

impl<Req, Resp> GrpcBidi<Req, Resp>
where
  Req: Message + Default + Send + 'static,
  Resp: Message + Send + 'static,
{
  /// Builds the reply from the inbound messages; it is sent while they are
  /// still arriving.
  pub fn respond<S>(
    self,
    reply: impl FnOnce(GrpcClientStream<Req>) -> S,
  ) -> GrpcServerStream<S, Resp>
  where
    S: Stream<Item = Result<Resp, GrpcStatus>> + Send + 'static,
  {
    GrpcServerStream::new(reply(self.inbound))
  }
}

impl<'a, Req, Resp> FromRequest<'a> for GrpcBidi<Req, Resp>
where
  Req: Message + Default + Send + 'static,
  Resp: Message + Send + 'static,
{
  type Error = GrpcError;
  const READY: Ready = Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      Ok(GrpcBidi {
        inbound: GrpcClientStream::<Req>::from_request(req).await?,
        _phantom: PhantomData,
      })
    }
  }
}

impl<Req, Resp> Stream for GrpcBidi<Req, Resp>
where
  Req: Message + Default + Send + 'static,
  Resp: Message + Send + Unpin + 'static,
{
  type Item = Result<Req, GrpcError>;

  fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    Pin::new(&mut self.get_mut().inbound).poll_next(cx)
  }
}
