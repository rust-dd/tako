//! HPACK header compression (RFC 7541).

use bytes::Bytes;

mod decoder;
mod encoder;
mod huffman;
mod static_table;
mod table;

pub use decoder::Decoder;
pub use encoder::Encoder;

/// A decoded header field; `sensitive` marks a never-indexed literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
  pub name: Bytes,
  pub value: Bytes,
  pub sensitive: bool,
}

/// Why a field block could not be decoded; RFC 9113 makes each a `COMPRESSION_ERROR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
  Truncated,
  IntegerOverflow,
  Huffman,
  InvalidIndex,
  TableSizeUpdate,
}
