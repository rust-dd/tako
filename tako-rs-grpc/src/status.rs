use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use prost::Message;
use prost_types::Any;
use tako_rs_core::responder::Responder;
use tako_rs_core::types::Response;

use super::metadata;

pub(super) const GRPC_CONTENT_TYPE: HeaderValue = HeaderValue::from_static("application/grpc");

/// gRPC status codes, see <https://grpc.github.io/grpc/core/md_doc_statuscodes.html>.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum GrpcStatusCode {
  Ok = 0,
  Cancelled = 1,
  Unknown = 2,
  InvalidArgument = 3,
  DeadlineExceeded = 4,
  NotFound = 5,
  AlreadyExists = 6,
  PermissionDenied = 7,
  ResourceExhausted = 8,
  FailedPrecondition = 9,
  Aborted = 10,
  OutOfRange = 11,
  Unimplemented = 12,
  Internal = 13,
  Unavailable = 14,
  DataLoss = 15,
  Unauthenticated = 16,
}

impl GrpcStatusCode {
  /// The decimal `grpc-status` value, without formatting or allocating.
  fn header_value(self) -> HeaderValue {
    const CODES: [&str; 17] = [
      "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15", "16",
    ];
    HeaderValue::from_static(CODES[self as usize])
  }
}

/// Percent-encodes `%` and every byte outside visible ASCII, as PROTOCOL-HTTP2 requires; a
/// raw non-ASCII byte would fail `HeaderValue` and drop the whole `grpc-message`.
fn percent_encode_grpc_message(s: &str) -> String {
  let mut out = String::with_capacity(s.len());
  for &b in s.as_bytes() {
    if (0x20..=0x7E).contains(&b) && b != b'%' {
      out.push(b as char);
    } else {
      out.push('%');
      out.push(hex_upper(b >> 4));
      out.push(hex_upper(b & 0x0F));
    }
  }
  out
}

#[inline]
fn hex_upper(n: u8) -> char {
  match n {
    0..=9 => (b'0' + n) as char,
    10..=15 => (b'A' + n - 10) as char,
    _ => unreachable!("hex_upper called with value > 15"),
  }
}

const GRPC_STATUS: HeaderName = HeaderName::from_static("grpc-status");
const GRPC_MESSAGE: HeaderName = HeaderName::from_static("grpc-message");
const GRPC_STATUS_DETAILS: HeaderName = HeaderName::from_static("grpc-status-details-bin");

/// How a call ends: a `grpc-status` code with an optional `grpc-message`, error details and
/// trailing metadata.
#[derive(Debug, Clone)]
pub struct GrpcStatus {
  pub code: GrpcStatusCode,
  pub message: Option<String>,
  /// Boxed to keep a stream's `Result<T, GrpcStatus>` small.
  extras: Option<Box<Extras>>,
}

#[derive(Debug, Clone, Default)]
struct Extras {
  details: Vec<Any>,
  trailers: HeaderMap,
}

/// `google.rpc.Status`, the content of `grpc-status-details-bin`.
#[derive(Clone, PartialEq, Message)]
struct RpcStatus {
  #[prost(int32, tag = "1")]
  code: i32,
  #[prost(string, tag = "2")]
  message: String,
  #[prost(message, repeated, tag = "3")]
  details: Vec<Any>,
}

impl GrpcStatus {
  pub fn ok() -> Self {
    Self {
      code: GrpcStatusCode::Ok,
      message: None,
      extras: None,
    }
  }

  pub fn error(code: GrpcStatusCode, message: impl Into<String>) -> Self {
    Self {
      code,
      message: Some(message.into()),
      extras: None,
    }
  }

  /// Adds a message that says more about the error, such as a `google.rpc.BadRequest`.
  /// `type_name` is its full Protobuf name. Clients read it from `grpc-status-details-bin`.
  pub fn with_detail(mut self, type_name: &str, detail: &impl Message) -> Self {
    self.extras().details.push(Any {
      type_url: format!("type.googleapis.com/{type_name}"),
      value: detail.encode_to_vec(),
    });
    self
  }

  /// Trailing metadata, sent with the status. Names the protocol sets itself are left out.
  pub fn with_trailers(mut self, trailers: HeaderMap) -> Self {
    self.extras().trailers = metadata::custom(trailers);
    self
  }

  pub(crate) fn deadline_exceeded() -> Self {
    Self::error(GrpcStatusCode::DeadlineExceeded, "deadline exceeded")
  }

  /// For a request in a compression the server cannot read: names the ones it can.
  pub(super) fn accepting_identity(mut self) -> Self {
    let name = HeaderName::from_static("grpc-accept-encoding");
    (self.extras().trailers).insert(name, HeaderValue::from_static("identity"));
    self
  }

  fn extras(&mut self) -> &mut Extras {
    self.extras.get_or_insert_default()
  }

  pub(crate) fn into_trailers(self) -> HeaderMap {
    let mut trailers = tako_rs_proto::recycle::take_headers();
    self.write(&mut trailers);
    trailers
  }

  fn write(self, headers: &mut HeaderMap) {
    headers.insert(GRPC_STATUS, self.code.header_value());
    if let Some(message) = self.message.as_deref()
      && !message.is_empty()
      && let Ok(value) = HeaderValue::from_str(&percent_encode_grpc_message(message))
    {
      headers.insert(GRPC_MESSAGE, value);
    }
    if let Some(extras) = self.extras {
      metadata::append(headers, extras.trailers);
      if !extras.details.is_empty() {
        let status = RpcStatus {
          code: self.code as i32,
          message: self.message.unwrap_or_default(),
          details: extras.details,
        };
        let value = metadata::encode_bin(status.encode_to_vec());
        headers.insert(GRPC_STATUS_DETAILS, value);
      }
    }
  }
}

/// Ends the call before any message, e.g. from `Result<GrpcServerStream<..>, GrpcStatus>`.
impl Responder for GrpcStatus {
  fn into_response(self) -> Response {
    let mut response = ().into_response();
    let headers = response.headers_mut();
    headers.insert(http::header::CONTENT_TYPE, GRPC_CONTENT_TYPE);
    self.write(headers);
    response
  }
}
