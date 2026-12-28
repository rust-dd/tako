use bytes::Bytes;
use futures_util::StreamExt;
use http::HeaderMap;
use prost::Message;

use super::GrpcError;
use super::framing::FrameDecoder;
use super::framing::grpc_encode;
use super::metadata;
use super::status::GRPC_CONTENT_TYPE;
use super::status::GrpcStatus;
use super::status::GrpcStatusCode;
use crate::body::TakoBody;
use crate::extractors::Entries;
use crate::extractors::FromRequest;
use crate::extractors::Ready;
use crate::extractors::body::BodyLimit;
use crate::extractors::body::Intake;
use crate::extractors::body::Terms;
use crate::responder::Responder;
use crate::types::Request;
use crate::types::Response;

/// Exactly one protobuf message, with no trailing data, under the request's [`BodyLimit`].
/// Accepts `application/grpc` and `application/grpc+proto`, with MIME parameters.
pub struct GrpcRequest<T: Message + Default> {
  pub message: T,
}

impl<'a, T> FromRequest<'a> for GrpcRequest<T>
where
  T: Message + Default + Send + 'static,
{
  type Error = GrpcError;
  const ENTRIES: Entries = Entries::BODY_LIMIT;
  const READY: Ready = Ready::IfBuffered;

  fn from_request(
    req: &'a mut Request,
  ) -> impl core::future::Future<Output = core::result::Result<Self, Self::Error>> + Send + 'a {
    async move {
      if !is_grpc_content_type(req) {
        return Err(GrpcError::InvalidContentType);
      }
      let limit = req
        .extensions()
        .get::<BodyLimit>()
        .copied()
        .unwrap_or_default();
      let intake = Intake::new(Terms::of(req.extensions()));
      let body = std::mem::take(req.body_mut());
      let mut messages = FrameDecoder::<T>::with_limit(body, limit.0).watched(intake);
      let message = messages.next().await.ok_or(GrpcError::InvalidFrame)??;
      match messages.next().await {
        None => Ok(GrpcRequest { message }),
        Some(Ok(_)) => Err(GrpcError::InvalidFrame),
        Some(Err(error)) => Err(error),
      }
    }
  }
}

pub(crate) fn is_grpc_content_type(req: &Request) -> bool {
  let Some(value) = req.headers().get(http::header::CONTENT_TYPE) else {
    return false;
  };
  let bytes = value.as_bytes();
  if bytes.eq_ignore_ascii_case(b"application/grpc")
    || bytes.eq_ignore_ascii_case(b"application/grpc+proto")
  {
    return true;
  }
  value
    .to_str()
    .ok()
    .and_then(|ct| ct.parse::<mime::Mime>().ok())
    .is_some_and(|ct| {
      ct.type_() == mime::APPLICATION
        && ct.subtype() == "grpc"
        && ct.suffix().is_none_or(|suffix| suffix == "proto")
    })
}

/// Unary reply: one message with `grpc-status` in trailers, or a trailers-only error.
pub struct GrpcResponse<T: Message> {
  message: Option<T>,
  metadata: HeaderMap,
  status: GrpcStatus,
}

impl<T: Message> GrpcResponse<T> {
  pub fn ok(message: T) -> Self {
    Self {
      message: Some(message),
      metadata: HeaderMap::new(),
      status: GrpcStatus::ok(),
    }
  }

  pub fn error(status: GrpcStatusCode, message: impl Into<String>) -> Self {
    Self {
      message: None,
      metadata: HeaderMap::new(),
      status: GrpcStatus::error(status, message),
    }
  }

  /// Initial metadata, sent as response headers. Names the protocol sets itself are left out.
  pub fn with_metadata(mut self, headers: HeaderMap) -> Self {
    self.metadata = metadata::custom(headers);
    self
  }

  /// Trailing metadata, see [`GrpcStatus::with_trailers`].
  pub fn with_trailers(mut self, trailers: HeaderMap) -> Self {
    self.status = self.status.with_trailers(trailers);
    self
  }
}

impl<T: Message> Responder for GrpcResponse<T> {
  fn into_response(self) -> Response {
    let mut resp = match self.message {
      // `grpc-status` travels in trailers after the message; clients such as
      // grpc-go reject a stream that ends on DATA without them.
      Some(message) => crate::responder::new_response(TakoBody::with_trailers(
        Bytes::from(grpc_encode(&message)),
        self.status.into_trailers(),
      )),
      None => self.status.into_response(),
    };
    let headers = resp.headers_mut();
    headers.insert(http::header::CONTENT_TYPE, GRPC_CONTENT_TYPE);
    metadata::append(headers, self.metadata);
    resp
  }
}
