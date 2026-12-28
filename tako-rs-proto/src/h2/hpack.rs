//! HPACK header compression (RFC 7541).

mod decoder;
mod encoder;
mod static_table;
mod table;

pub use decoder::Decoder;
pub use encoder::Encoder;

/// Why a field block could not be decoded; RFC 9113 makes each a `COMPRESSION_ERROR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
  Truncated,
  IntegerOverflow,
  Huffman,
  InvalidIndex,
  TableSizeUpdate,
}
