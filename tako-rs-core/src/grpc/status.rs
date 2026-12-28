use http::HeaderMap;

use crate::body::TakoBody;
use crate::responder::Responder;
use crate::types::Response;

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
  fn header_value(self) -> http::HeaderValue {
    const CODES: [&str; 17] = [
      "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15", "16",
    ];
    http::HeaderValue::from_static(CODES[self as usize])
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

const GRPC_STATUS: http::HeaderName = http::HeaderName::from_static("grpc-status");
const GRPC_MESSAGE: http::HeaderName = http::HeaderName::from_static("grpc-message");

pub(crate) fn build_grpc_error_response(status: GrpcStatusCode, message: &str) -> Response {
  let mut resp = Response::new(TakoBody::empty());
  resp.headers_mut().insert(
    http::header::CONTENT_TYPE,
    http::HeaderValue::from_static("application/grpc"),
  );
  resp
    .headers_mut()
    .insert(GRPC_STATUS, status.header_value());
  if !message.is_empty()
    && let Ok(val) = http::HeaderValue::from_str(&percent_encode_grpc_message(message))
  {
    resp.headers_mut().insert(GRPC_MESSAGE, val);
  }
  resp
}

/// A `grpc-status` code and optional `grpc-message`, sent as trailers.
#[derive(Debug, Clone)]
pub struct GrpcStatus {
  pub code: GrpcStatusCode,
  pub message: Option<String>,
}

impl GrpcStatus {
  pub fn ok() -> Self {
    Self {
      code: GrpcStatusCode::Ok,
      message: None,
    }
  }

  pub fn error(code: GrpcStatusCode, message: impl Into<String>) -> Self {
    Self {
      code,
      message: Some(message.into()),
    }
  }

  pub(crate) fn deadline_exceeded() -> Self {
    Self::error(GrpcStatusCode::DeadlineExceeded, "deadline exceeded")
  }

  pub(crate) fn write_trailers(&self) -> HeaderMap {
    let mut t = crate::recycle::take_headers();
    t.insert(GRPC_STATUS, self.code.header_value());
    if let Some(msg) = self.message.as_deref()
      && let Ok(v) = http::HeaderValue::from_str(&percent_encode_grpc_message(msg))
    {
      t.insert(GRPC_MESSAGE, v);
    }
    t
  }
}

/// Ends the call before any message, e.g. from `Result<GrpcServerStream<..>, GrpcStatus>`.
impl Responder for GrpcStatus {
  fn into_response(self) -> Response {
    build_grpc_error_response(self.code, self.message.as_deref().unwrap_or(""))
  }
}
