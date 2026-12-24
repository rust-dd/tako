use bytes::Bytes;
use bytes::BytesMut;

use super::DecodeError;
use super::field_size;
use super::static_table::STATIC;
use crate::fields::Field;
use crate::h3::varint;
use crate::huffman;

/// Decoded string bytes one arena allocation holds.
const ARENA_BLOCK: usize = 4096;

/// Decodes a connection's request field sections. Strings are copied or Huffman-decoded into
/// one arena and split off it, so decoded fields never pin the packet buffers they came in.
#[derive(Debug)]
pub struct Decoder {
  max_size: u64,
  arena: BytesMut,
}

impl Decoder {
  /// `max_size` is our `SETTINGS_MAX_FIELD_SECTION_SIZE`.
  #[must_use]
  pub fn new(max_size: u64) -> Self {
    Self {
      max_size,
      arena: BytesMut::new(),
    }
  }

  /// Decodes one field section into `out`; `Ok(false)` as soon as the fields exceed the limit,
  /// since no table state depends on decoding the rest.
  pub fn decode(&mut self, block: &[u8], out: &mut Vec<Field>) -> Result<bool, DecodeError> {
    let mut pos = 0;
    if integer(block, &mut pos, 8)? != 0 {
      return Err(DecodeError::DynamicTable);
    }
    // With a Required Insert Count of 0, a Sign bit of 1 always gives a negative Base.
    if block.get(pos).ok_or(DecodeError::Truncated)? & 0x80 != 0 {
      return Err(DecodeError::DynamicTable);
    }
    integer(block, &mut pos, 7)?;
    let mut size = 0u64;
    while let Some(&byte) = block.get(pos) {
      let field = match byte >> 4 {
        0b1100..=0b1111 => {
          let (name, value) = entry(integer(block, &mut pos, 6)?)?;
          Field {
            name: Bytes::from_static(name),
            value: Bytes::from_static(value),
            sensitive: false,
          }
        }
        0b0101 | 0b0111 => {
          let (name, _) = entry(integer(block, &mut pos, 4)?)?;
          Field {
            name: Bytes::from_static(name),
            value: self.string(block, &mut pos, 7)?,
            sensitive: byte & 0x20 != 0,
          }
        }
        0b0010 | 0b0011 => Field {
          name: self.string(block, &mut pos, 3)?,
          value: self.string(block, &mut pos, 7)?,
          sensitive: byte & 0x10 != 0,
        },
        _ => return Err(DecodeError::DynamicTable),
      };
      size += field_size(&field.name, &field.value);
      if size > self.max_size {
        return Ok(false);
      }
      out.push(field);
    }
    Ok(true)
  }

  /// A string literal whose length is an integer with a `prefix`-bit prefix, the Huffman flag
  /// being the bit above it.
  fn string(&mut self, block: &[u8], pos: &mut usize, prefix: u8) -> Result<Bytes, DecodeError> {
    let coded = block.get(*pos).ok_or(DecodeError::Truncated)? & (1 << prefix) != 0;
    let len = integer(block, pos, prefix)?;
    let start = *pos;
    let raw = usize::try_from(len)
      .ok()
      .and_then(|len| block.get(start..start.checked_add(len)?))
      .ok_or(DecodeError::Truncated)?;
    *pos += raw.len();
    if raw.is_empty() {
      return Ok(Bytes::new());
    }
    let room = if coded {
      raw.len() * 8 / 5 + 1
    } else {
      raw.len()
    };
    if self.arena.capacity() - self.arena.len() < room {
      self.arena.reserve(room.max(ARENA_BLOCK));
    }
    if !coded {
      self.arena.extend_from_slice(raw);
    } else if huffman::decode(raw, &mut self.arena).is_err() {
      self.arena.clear();
      return Err(DecodeError::Huffman);
    }
    Ok(self.arena.split().freeze())
  }
}

fn entry(index: u64) -> Result<(&'static [u8], &'static [u8]), DecodeError> {
  usize::try_from(index)
    .ok()
    .and_then(|index| STATIC.get(index))
    .copied()
    .ok_or(DecodeError::InvalidIndex)
}

/// A prefixed integer (RFC 7541, section 5.1) of at most 62 bits.
pub(crate) fn integer(block: &[u8], pos: &mut usize, prefix: u8) -> Result<u64, DecodeError> {
  let mask = ((1u16 << prefix) - 1) as u8;
  let first = block.get(*pos).ok_or(DecodeError::Truncated)? & mask;
  *pos += 1;
  if first < mask {
    return Ok(u64::from(first));
  }
  let mut value = u64::from(mask);
  let mut shift = 0;
  loop {
    let byte = *block.get(*pos).ok_or(DecodeError::Truncated)?;
    *pos += 1;
    value += u64::from(byte & 0x7f) << shift;
    if byte & 0x80 == 0 {
      return if value <= varint::MAX {
        Ok(value)
      } else {
        Err(DecodeError::IntegerOverflow)
      };
    }
    shift += 7;
    if shift > 56 {
      return Err(DecodeError::IntegerOverflow);
    }
  }
}
