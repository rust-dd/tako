//! PROXY protocol v1 (text) and v2 (binary) headers, which a load balancer such as `HAProxy` or
//! AWS NLB prepends to a TCP connection to name the real client.

use std::fmt;

use header::MAX_PROXY_ADDR_LEN;

mod crc32c;
mod header;
mod v1;
mod v2;

pub use header::ProxyHeader;
pub use header::ProxyTlsInfo;
pub use header::ProxyTlv;
pub use header::ProxyTransport;
pub use header::ProxyVersion;

/// What [`parse`] makes of the bytes a connection has sent so far.
#[allow(
  clippy::large_enum_variant,
  reason = "a connection parses one header, and the caller moves it out at once"
)]
#[derive(Debug, Clone)]
pub enum Parsed {
  /// At least `needed` more bytes are required; reading no more than that never takes bytes
  /// that follow a valid header.
  Incomplete {
    needed: usize,
  },
  /// The header and the number of bytes it took from the front of the buffer.
  Header(ProxyHeader, usize),
  Invalid(Error),
}

/// Why a PROXY header was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
  /// Neither the v1 `PROXY ` prefix nor the v2 signature.
  Signature,
  /// A v1 line without its CRLF in the 107 bytes the specification allows.
  V1TooLong,
  V1Utf8,
  /// A v1 protocol other than `TCP4`, `TCP6` and `UNKNOWN`.
  V1Protocol,
  /// A `TCP4` or `TCP6` line with fewer than its four address fields.
  V1Fields,
  V1Address,
  V1Port,
  V2Version(u8),
  /// A v2 command other than LOCAL and PROXY.
  V2Command(u8),
  /// A v2 family above `AF_UNIX` or transport above `DGRAM`, as the raw byte.
  V2Family(u8),
  /// A v2 address block over the length cap that bounds each connection's buffer.
  V2TooLong(usize),
  /// A v2 address block shorter than its family's addresses.
  V2Truncated {
    len: usize,
    required: usize,
  },
  /// A `PP2_TYPE_CRC32C` TLV whose checksum does not match the header.
  V2Checksum,
  /// A v2 TLV, or an SSL sub-TLV, whose length runs past the end of what holds it.
  V2Tlv,
}

impl fmt::Display for Error {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match *self {
      Self::Signature => f.write_str("invalid PROXY protocol header: unrecognized signature"),
      Self::V1TooLong => f.write_str("PROXY v1 header exceeds maximum length"),
      Self::V1Utf8 => f.write_str("invalid UTF-8 in PROXY v1 header"),
      Self::V1Protocol => f.write_str("unknown PROXY v1 protocol"),
      Self::V1Fields => f.write_str("incomplete PROXY v1 TCP header"),
      Self::V1Address => f.write_str("bad IP address in PROXY v1 header"),
      Self::V1Port => f.write_str("bad port in PROXY v1 header"),
      Self::V2Version(version) => write!(f, "unsupported PROXY v2 version: {version}"),
      Self::V2Command(command) => write!(f, "unsupported PROXY v2 command: {command}"),
      Self::V2Family(byte) => write!(f, "invalid PROXY v2 family/protocol: {byte:#04x}"),
      Self::V2TooLong(len) => write!(f, "PROXY v2 addr_len {len} exceeds {MAX_PROXY_ADDR_LEN}"),
      Self::V2Truncated { len, required } => {
        write!(
          f,
          "PROXY v2 address block has {len} bytes, requires {required}"
        )
      }
      Self::V2Checksum => f.write_str("PROXY v2 CRC32C checksum mismatch"),
      Self::V2Tlv => f.write_str("PROXY v2 TLV runs past the end of the header"),
    }
  }
}

impl std::error::Error for Error {}

/// Parses the v1 or v2 header at the front of `buf`, which holds the bytes read so far.
pub fn parse(buf: &[u8]) -> Parsed {
  match buf.first() {
    None => Parsed::Incomplete {
      needed: v1::MIN_LEN,
    },
    Some(&byte) if byte == v2::SIGNATURE[0] => v2::parse(buf),
    Some(_) => v1::parse(buf),
  }
}
