use std::marker::PhantomData;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use futures_util::Stream;
use http_body::Body;
use prost::Message;
use tako_rs_core::body::SharedBuf;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::body::BodyReadError;
use tako_rs_core::extractors::body::Intake;
use tako_rs_core::extractors::body::Parts;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Response;

use super::status::GrpcStatus;
use super::status::GrpcStatusCode;

/// Largest message a request frame may declare, the `grpc-go` and `tonic` default.
pub const MAX_GRPC_MESSAGE_SIZE: usize = 4 * 1024 * 1024;

/// Length of the `[compressed: u8][length: u32 BE]` prefix.
const PREFIX_LEN: usize = 5;

/// Rejection of a gRPC request, answered with a trailers-only response.
#[derive(Debug)]
#[non_exhaustive]
pub enum GrpcError {
  /// Content-Type is neither native protobuf `application/grpc` nor `application/grpc+proto`.
  InvalidContentType,
  BodyReadError(String),
  /// The body ends inside a frame, or a frame is malformed.
  InvalidFrame,
  /// A frame declares more than [`MAX_GRPC_MESSAGE_SIZE`]; sent as `ResourceExhausted`, as
  /// `grpc-go` and `tonic` do, so clients may back off and retry.
  MessageTooLarge,
  /// The body or message was over the memory budget, sent as `Unavailable`, or arrived too
  /// slowly, sent as `DeadlineExceeded`.
  Refused(BodyReadError),
  /// A unary request exceeds its configured aggregate [`BodyLimit`](tako_rs_core::extractors::body::BodyLimit).
  BodyTooLarge,
  DecodeError(String),
  /// A frame is compressed; sent as `Unimplemented`.
  CompressionUnsupported,
}

impl GrpcError {
  fn status_parts(&self) -> (GrpcStatusCode, &'static str) {
    match self {
      GrpcError::InvalidContentType => (
        // `Unimplemented`, not `InvalidArgument`: the protocol is unsupported, not the payload.
        GrpcStatusCode::Unimplemented,
        "invalid content-type; expected application/grpc or application/grpc+proto",
      ),
      GrpcError::BodyReadError(_) => (GrpcStatusCode::Internal, "failed to read request body"),
      GrpcError::InvalidFrame => (GrpcStatusCode::InvalidArgument, "malformed gRPC frame"),
      GrpcError::MessageTooLarge => (
        GrpcStatusCode::ResourceExhausted,
        "grpc message exceeds MAX_GRPC_MESSAGE_SIZE",
      ),
      GrpcError::BodyTooLarge => (
        GrpcStatusCode::ResourceExhausted,
        "grpc request exceeds the configured body limit",
      ),
      GrpcError::Refused(BodyReadError::TooSlow) => (
        GrpcStatusCode::DeadlineExceeded,
        "request body arrived too slowly",
      ),
      GrpcError::Refused(_) => (
        GrpcStatusCode::Unavailable,
        "the server holds too many unfinished messages",
      ),
      GrpcError::DecodeError(_) => (
        GrpcStatusCode::InvalidArgument,
        "failed to decode protobuf message",
      ),
      GrpcError::CompressionUnsupported => (
        GrpcStatusCode::Unimplemented,
        "compressed messages are not supported",
      ),
    }
  }
}

impl std::fmt::Display for GrpcError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let (_, message) = self.status_parts();
    match self {
      Self::BodyReadError(reason) | Self::DecodeError(reason) => write!(f, "{message}: {reason}"),
      _ => f.write_str(message),
    }
  }
}

impl std::error::Error for GrpcError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::Refused(error) => Some(error),
      _ => None,
    }
  }
}

impl From<BodyReadError> for GrpcError {
  fn from(error: BodyReadError) -> Self {
    match error {
      BodyReadError::TooLarge => Self::BodyTooLarge,
      BodyReadError::Read(error) => Self::BodyReadError(error),
      error => Self::Refused(error),
    }
  }
}

/// Lets `?` turn a [`GrpcClientStream`](super::GrpcClientStream) error into a reply's status.
impl From<GrpcError> for GrpcStatus {
  fn from(error: GrpcError) -> Self {
    let (code, message) = error.status_parts();
    let status = GrpcStatus::error(code, message);
    match error {
      GrpcError::CompressionUnsupported => status.accepting_identity(),
      _ => status,
    }
  }
}

impl Responder for GrpcError {
  fn into_response(self) -> Response {
    tako_rs_core::responder::FrameworkGenerated::mark(GrpcStatus::from(self).into_response())
  }
}

/// Encodes `msg` as one uncompressed length-prefixed frame; panics past `u32::MAX` bytes.
pub fn grpc_encode<T: Message>(msg: &T) -> Vec<u8> {
  let len = msg.encoded_len();
  let mut frame = Vec::with_capacity(PREFIX_LEN + len);
  frame.extend_from_slice(&frame_prefix(len));
  // `encode` would compute the length once more, which visits every field.
  msg.encode_raw(&mut frame);
  frame
}

/// Appends one frame to `buf`, so consecutive messages can share a DATA frame.
pub(crate) fn encode_into<T: Message>(msg: &T, buf: &mut BytesMut) {
  let len = msg.encoded_len();
  buf.reserve(PREFIX_LEN + len);
  buf.extend_from_slice(&frame_prefix(len));
  msg.encode_raw(buf);
}

fn frame_prefix(len: usize) -> [u8; PREFIX_LEN] {
  let Ok(len) = u32::try_from(len) else {
    panic!(
      "grpc_encode: message of {len} bytes exceeds u32::MAX (4 GiB) — gRPC length-prefix would wrap"
    );
  };
  let [a, b, c, d] = len.to_be_bytes();
  // The leading 0 is the compressed flag: messages are never compressed.
  [0, a, b, c, d]
}

/// Decodes the first frame of `data`; compressed frames are rejected.
pub fn grpc_decode<T: Message + Default>(data: &[u8]) -> Result<T, GrpcError> {
  if data.len() < PREFIX_LEN {
    return Err(GrpcError::InvalidFrame);
  }
  let message = data[PREFIX_LEN..]
    .get(..message_len(data)?)
    .ok_or(GrpcError::InvalidFrame)?;
  T::decode(message).map_err(|e| GrpcError::DecodeError(e.to_string()))
}

/// Decodes frames as they arrive, sharing complete messages with their DATA chunk.
/// Fragmented messages buffer at most one message plus one chunk; the first error ends the stream.
pub(crate) struct FrameDecoder<T> {
  body: TakoBody,
  chunk: Bytes,
  /// The start of a frame's prefix, when a chunk ends inside it.
  prefix: Vec<u8>,
  /// A message whose end has not arrived.
  partial: Option<Parts>,
  done: bool,
  /// Body bytes still allowed, `None` for no limit.
  remaining: Option<usize>,
  intake: Option<Intake>,
  message: PhantomData<fn() -> T>,
}

impl<T> FrameDecoder<T> {
  pub(crate) fn new(body: TakoBody) -> Self {
    Self::with_limit(body, None)
  }

  /// Like [`new`](Self::new), failing with [`GrpcError::BodyTooLarge`] past `limit` body bytes.
  pub(crate) fn with_limit(body: TakoBody, limit: Option<usize>) -> Self {
    Self {
      body,
      chunk: Bytes::new(),
      prefix: Vec::new(),
      partial: None,
      done: false,
      remaining: limit,
      intake: None,
      message: PhantomData,
    }
  }

  /// Counts partial messages and their pace with `intake`.
  pub(crate) fn watched(mut self, intake: Intake) -> Self {
    self.intake = Some(intake);
    self
  }

  fn finish(&mut self, item: Option<Result<T, GrpcError>>) -> Poll<Option<Result<T, GrpcError>>> {
    self.done = true;
    self.chunk = Bytes::new();
    self.partial = None;
    self.intake = None;
    Poll::Ready(item)
  }

  /// Takes the next message from the chunk if its end is there, or else all of the chunk.
  fn next_message(&mut self) -> Result<Option<Bytes>, GrpcError> {
    if self.partial.is_none() {
      let Some(len) = self.next_len()? else {
        return Ok(None);
      };
      if self.chunk.len() >= len {
        return Ok(Some(self.chunk.split_to(len)));
      }
      self.partial = Some(Parts::new(len));
    }
    if let Some(parts) = &mut self.partial
      && !self.chunk.is_empty()
    {
      let more = parts.missing().min(self.chunk.len());
      parts.push(self.chunk.split_to(more));
    }
    let whole = self.partial.take_if(|parts| parts.missing() == 0);
    Ok(whole.map(Parts::finish))
  }

  /// Takes a frame's prefix from the chunk: the length of the message after it.
  fn next_len(&mut self) -> Result<Option<usize>, GrpcError> {
    if self.prefix.is_empty() && self.chunk.len() >= PREFIX_LEN {
      let len = message_len(&self.chunk)?;
      self.chunk.advance(PREFIX_LEN);
      return Ok(Some(len));
    }
    let more = (PREFIX_LEN - self.prefix.len()).min(self.chunk.len());
    self.prefix.extend_from_slice(&self.chunk.split_to(more));
    if self.prefix.len() < PREFIX_LEN {
      return Ok(None);
    }
    let len = message_len(&self.prefix)?;
    self.prefix.clear();
    Ok(Some(len))
  }
}

fn message_len(prefix: &[u8]) -> Result<usize, GrpcError> {
  if prefix[0] != 0 {
    return Err(GrpcError::CompressionUnsupported);
  }
  let len = u32::from_be_bytes([prefix[1], prefix[2], prefix[3], prefix[4]]) as usize;
  if len > MAX_GRPC_MESSAGE_SIZE {
    return Err(GrpcError::MessageTooLarge);
  }
  Ok(len)
}

impl<T: Message + Default> Stream for FrameDecoder<T> {
  type Item = Result<T, GrpcError>;

  fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    let this = self.get_mut();
    loop {
      if this.done {
        return Poll::Ready(None);
      }
      let message = this.next_message().and_then(|message| {
        let decoded = message.map(|message| T::decode(SharedBuf::new(&message)));
        (decoded.transpose()).map_err(|error| GrpcError::DecodeError(error.to_string()))
      });
      match message {
        Ok(Some(message)) => return Poll::Ready(Some(Ok(message))),
        Err(error) => return this.finish(Some(Err(error))),
        Ok(None) => {}
      }
      match Pin::new(&mut this.body).poll_frame(cx) {
        Poll::Ready(Some(Ok(frame))) => {
          if let Ok(data) = frame.into_data() {
            if let Some(remaining) = &mut this.remaining {
              let Some(left) = remaining.checked_sub(data.len()) else {
                return this.finish(Some(Err(GrpcError::BodyTooLarge)));
              };
              *remaining = left;
            }
            if let Some(intake) = &mut this.intake {
              intake.receive(data.len());
            }
            this.chunk = data;
          }
        }
        Poll::Ready(Some(Err(error))) => {
          let error = BodyReadError::from_boxed(error).into();
          return this.finish(Some(Err(error)));
        }
        Poll::Ready(None) => {
          let truncated = !this.prefix.is_empty() || this.partial.is_some();
          return this.finish(truncated.then_some(Err(GrpcError::InvalidFrame)));
        }
        Poll::Pending => {
          return match &mut this.intake {
            Some(intake) => match intake.wait(cx, this.partial.as_ref().map_or(0, Parts::held)) {
              Ok(()) => Poll::Pending,
              Err(error) => this.finish(Some(Err(error.into()))),
            },
            None => Poll::Pending,
          };
        }
      }
    }
  }
}
