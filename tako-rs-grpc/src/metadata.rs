//! Binary metadata: a field whose name ends in `-bin` carries bytes, base64-encoded.

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::GeneralPurpose;
use base64::engine::general_purpose::NO_PAD;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;

use super::GrpcStatus;
use super::GrpcStatusCode;

/// Writes no padding and reads values with or without it, as the protocol asks.
const BASE64: GeneralPurpose = GeneralPurpose::new(
  &STANDARD,
  NO_PAD.with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// The value of a `-bin` field.
pub fn encode_bin(bytes: impl AsRef<[u8]>) -> HeaderValue {
  HeaderValue::try_from(BASE64.encode(bytes)).expect("base64 is visible ASCII")
}

/// The values of the `-bin` field `name`, which may share a line; `InvalidArgument` for one
/// that is not base64.
pub fn decode_bin(
  headers: &HeaderMap,
  name: &str,
) -> impl Iterator<Item = Result<Vec<u8>, GrpcStatus>> {
  let lines = headers.get_all(name).into_iter();
  let values = lines.flat_map(|line| line.as_bytes().split(|&byte| byte == b','));
  values.map(move |value| {
    BASE64.decode(value.trim_ascii()).map_err(|_| {
      let message = format!("metadata field {name} is not base64");
      GrpcStatus::error(GrpcStatusCode::InvalidArgument, message)
    })
  })
}

/// Fields of the protocol, which would come along with the headers of another call.
const PROTOCOL: [HeaderName; 6] = [
  http::header::CONTENT_LENGTH,
  http::header::CONTENT_TYPE,
  HeaderName::from_static("grpc-accept-encoding"),
  HeaderName::from_static("grpc-encoding"),
  HeaderName::from_static("grpc-message"),
  HeaderName::from_static("grpc-status"),
];

pub(super) fn custom(mut metadata: HeaderMap) -> HeaderMap {
  for name in &PROTOCOL {
    metadata.remove(name);
  }
  metadata
}

/// Unlike `extend`, keeps the values that `headers` has under the same name.
pub(super) fn append(headers: &mut HeaderMap, metadata: HeaderMap) {
  if metadata.is_empty() {
    return;
  }
  let mut last = None;
  for (name, value) in metadata {
    // Only the first value of a name comes with it.
    last = name.or(last);
    if let Some(name) = &last {
      headers.append(name, value);
    }
  }
}
