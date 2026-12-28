//! QPACK (RFC 9204) with the static table only: our SETTINGS keep the table capacity at 0, so
//! neither side uses a dynamic table or needs an encoder or decoder stream (section 4.2).

mod decoder;
mod encoder;
mod instructions;
mod static_table;

pub use decoder::Decoder;
pub use encoder::encode;
pub use encoder::encode_fields;
pub(crate) use instructions::DecoderStream;
pub(crate) use instructions::check_encoder_stream;

/// Why a field section could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
  Truncated,
  /// An integer above 62 bits; RFC 9204, section 7.4 makes this a stream error.
  IntegerOverflow,
  Huffman,
  /// A static table index past its 99 entries.
  InvalidIndex,
  /// A non-zero Required Insert Count, a negative Base or a dynamic table reference, none of
  /// which a table capacity of 0 allows.
  DynamicTable,
}

/// A field's size as RFC 9114, section 4.2.2 counts it: name and value plus 32 bytes.
pub(crate) fn field_size(name: &[u8], value: &[u8]) -> u64 {
  (name.len() + value.len() + 32) as u64
}
