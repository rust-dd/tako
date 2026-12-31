use http::StatusCode;
use tako_rs_core::extractors::body::BodyReadError;
use tako_rs_core::responder::Responder;

/// Rejection of [`TakoMultipart`](crate::multipart::TakoMultipart), or a failure while its
/// fields are read.
#[derive(Debug)]
#[non_exhaustive]
pub enum MultipartError {
  MissingContentType,
  /// The `Content-Type` header is not visible ASCII.
  InvalidUtf8,
  /// The `Content-Type` is not `multipart/form-data` or lacks a boundary.
  BoundaryParseError(String),
  /// The form is not built as RFC 7578 asks.
  Malformed(&'static str),
  /// The body ended before the form did.
  Incomplete,
  /// A field exceeded the configured `per_part_size_limit`.
  FieldTooLarge {
    field: Option<String>,
    limit: u64,
  },
  /// The body exceeded the configured `total_size_limit`.
  BodyTooLarge {
    limit: u64,
  },
  /// The body could not be read.
  Read(BodyReadError),
  /// The configured `max_parts` count was exceeded.
  TooManyParts,
  /// A part's content type is not in the configured allow-list.
  DisallowedContentType(String),
}

impl Responder for MultipartError {
  fn into_response(self) -> tako_rs_core::types::Response {
    tako_rs_core::responder::FrameworkGenerated::mark(match self {
      MultipartError::MissingContentType => {
        (StatusCode::BAD_REQUEST, "Missing Content-Type header").into_response()
      }
      MultipartError::InvalidUtf8 => (
        StatusCode::BAD_REQUEST,
        "Content-Type header contains invalid UTF-8",
      )
        .into_response(),
      MultipartError::BoundaryParseError(err) => (
        StatusCode::BAD_REQUEST,
        format!("Not multipart/form-data or boundary missing: {err}"),
      )
        .into_response(),
      MultipartError::Read(error) => error.into_response(),
      MultipartError::FieldTooLarge { .. } | MultipartError::BodyTooLarge { .. } => {
        (StatusCode::PAYLOAD_TOO_LARGE, self.to_string()).into_response()
      }
      MultipartError::Malformed(_) | MultipartError::Incomplete => {
        (StatusCode::BAD_REQUEST, self.to_string()).into_response()
      }
      MultipartError::TooManyParts => (
        StatusCode::PAYLOAD_TOO_LARGE,
        "too many multipart parts in request",
      )
        .into_response(),
      MultipartError::DisallowedContentType(ct) => (
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        format!("part content-type not allowed: {ct}"),
      )
        .into_response(),
    })
  }
}

impl std::fmt::Display for MultipartError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::MissingContentType => f.write_str("missing Content-Type header"),
      Self::InvalidUtf8 => f.write_str("invalid Content-Type header encoding"),
      Self::BoundaryParseError(error) => write!(f, "invalid multipart boundary: {error}"),
      Self::Malformed(what) => write!(f, "malformed multipart body: {what}"),
      Self::Incomplete => f.write_str("incomplete multipart body"),
      Self::FieldTooLarge { field, limit } => {
        let field = field.as_deref().unwrap_or("<unnamed>");
        write!(
          f,
          "multipart field {field:?} exceeds the limit of {limit} bytes"
        )
      }
      Self::BodyTooLarge { limit } => {
        write!(f, "multipart body exceeds the limit of {limit} bytes")
      }
      Self::Read(error) => error.fmt(f),
      Self::TooManyParts => f.write_str("too many multipart parts in request"),
      Self::DisallowedContentType(content_type) => {
        write!(f, "part content-type not allowed: {content_type}")
      }
    }
  }
}

impl std::error::Error for MultipartError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::Read(error) => Some(error),
      _ => None,
    }
  }
}

/// Rejection of [`TakoTypedMultipart`](crate::multipart::TakoTypedMultipart).
#[derive(Debug)]
#[non_exhaustive]
pub enum TypedMultipartError {
  MissingContentType,
  /// The `Content-Type` header is not visible ASCII, or a text field is not UTF-8.
  InvalidUtf8,
  /// The `Content-Type` is not `multipart/form-data` or lacks a boundary.
  BoundaryParseError(String),
  /// A field failed to parse.
  FieldError(String),
  /// A field exceeded the configured `per_part_size_limit`.
  FieldTooLarge(String),
  /// The body exceeds the shared buffering cap or the multipart whole-request cap.
  BodyTooLarge,
  /// The body was over the memory budget, or it or a field arrived too slowly.
  Refused(BodyReadError),
  /// The server could not store a field, as on a full disk. The error is logged, not sent.
  Io(anyhow::Error),
  /// The collected fields do not deserialize into the target type.
  DeserializationError(String),
  /// A part's content type is not in the configured allow-list.
  DisallowedContentType(String),
  /// The configured `max_parts` count was exceeded.
  TooManyParts,
}

impl From<MultipartError> for TypedMultipartError {
  fn from(error: MultipartError) -> Self {
    match error {
      MultipartError::MissingContentType => Self::MissingContentType,
      MultipartError::InvalidUtf8 => Self::InvalidUtf8,
      MultipartError::BoundaryParseError(error) => Self::BoundaryParseError(error),
      MultipartError::DisallowedContentType(content_type) => {
        Self::DisallowedContentType(content_type)
      }
      MultipartError::TooManyParts => Self::TooManyParts,
      MultipartError::BodyTooLarge { .. } => Self::BodyTooLarge,
      MultipartError::FieldTooLarge { .. } => Self::FieldTooLarge(error.to_string()),
      MultipartError::Read(BodyReadError::TooLarge) => Self::BodyTooLarge,
      MultipartError::Read(error) => Self::Refused(error),
      MultipartError::Malformed(_) | MultipartError::Incomplete => {
        Self::FieldError(error.to_string())
      }
    }
  }
}

impl TypedMultipartError {
  pub(super) fn from_field(error: impl Into<anyhow::Error>) -> Self {
    let error = match error.into().downcast::<MultipartError>() {
      Ok(error) => return error.into(),
      Err(error) => error,
    };
    for source in error.chain() {
      match source.downcast_ref::<MultipartError>() {
        Some(MultipartError::BodyTooLarge { .. }) => return Self::BodyTooLarge,
        Some(large @ MultipartError::FieldTooLarge { .. }) => {
          return Self::FieldTooLarge(large.to_string());
        }
        _ => {}
      }
      match source.downcast_ref::<BodyReadError>() {
        Some(BodyReadError::TooLarge) => return Self::BodyTooLarge,
        Some(refused) => return Self::Refused(refused.clone()),
        None => {}
      }
    }
    if error.chain().any(is_server_error) {
      return Self::Io(error);
    }
    Self::FieldError(error.to_string())
  }
}

/// Whether `error` is an I/O error that says nothing about the client's data.
fn is_server_error(error: &(dyn std::error::Error + 'static)) -> bool {
  use std::io::ErrorKind::InvalidData;
  use std::io::ErrorKind::UnexpectedEof;
  let Some(error) = error.downcast_ref::<std::io::Error>() else {
    return false;
  };
  match error.get_ref() {
    Some(wrapped) if wrapped.is::<MultipartError>() => false,
    _ => !matches!(error.kind(), InvalidData | UnexpectedEof),
  }
}

impl std::fmt::Display for TypedMultipartError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::MissingContentType => f.write_str("Missing Content-Type header"),
      Self::InvalidUtf8 => f.write_str("Content-Type header contains invalid UTF-8"),
      Self::BoundaryParseError(error) => {
        write!(f, "Not multipart/form-data or boundary missing: {error}")
      }
      Self::FieldError(error) => write!(f, "Field processing error: {error}"),
      Self::FieldTooLarge(error) => f.write_str(error),
      Self::BodyTooLarge => f.write_str("multipart body exceeds the configured limit"),
      Self::Refused(error) => error.fmt(f),
      Self::Io(error) => write!(f, "a multipart field could not be stored: {error:#}"),
      Self::DeserializationError(error) => write!(f, "Deserialization error: {error}"),
      Self::DisallowedContentType(content_type) => {
        write!(f, "part content-type not allowed: {content_type}")
      }
      Self::TooManyParts => f.write_str("too many multipart parts in request"),
    }
  }
}

impl std::error::Error for TypedMultipartError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::Refused(error) => Some(error),
      Self::Io(error) => Some(error.as_ref()),
      _ => None,
    }
  }
}

impl Responder for TypedMultipartError {
  fn into_response(self) -> tako_rs_core::types::Response {
    let mut message = self.to_string();
    let status = match self {
      Self::Refused(error) => return error.into_response(),
      Self::Io(_) => {
        tracing::error!("{message}");
        "the form could not be stored".clone_into(&mut message);
        StatusCode::INTERNAL_SERVER_ERROR
      }
      Self::MissingContentType
      | Self::InvalidUtf8
      | Self::BoundaryParseError(_)
      | Self::FieldError(_)
      | Self::DeserializationError(_) => StatusCode::BAD_REQUEST,
      Self::FieldTooLarge(_) | Self::BodyTooLarge | Self::TooManyParts => {
        StatusCode::PAYLOAD_TOO_LARGE
      }
      Self::DisallowedContentType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
    };
    tako_rs_core::responder::FrameworkGenerated::mark((status, message).into_response())
  }
}
