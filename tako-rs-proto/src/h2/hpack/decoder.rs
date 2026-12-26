use std::ops::Range;

use bytes::Bytes;
use bytes::BytesMut;

use super::DecodeError;
use super::static_table::STATIC;
use super::table::Table;
use super::table::entry_size;
use crate::fields::Field;
use crate::huffman;

/// HPACK decoder for one connection's request field blocks.
#[derive(Debug)]
pub struct Decoder {
  table: Table,
  max_table_size: usize,
  max_list_size: usize,
  /// Huffman output: strings are decoded here and split off, so they share one allocation.
  arena: BytesMut,
  /// The strings of table entries, whose blocks only hold such strings: a small entry would
  /// otherwise keep a whole read buffer or another request's strings alive.
  table_arena: BytesMut,
}

/// String bytes one arena allocation holds.
const ARENA_BLOCK: usize = 1024;

impl Decoder {
  /// `max_table_size` is our `SETTINGS_HEADER_TABLE_SIZE`; `max_list_size` bounds one block's
  /// fields as RFC 9113 counts them.
  #[must_use]
  pub fn new(max_table_size: usize, max_list_size: usize) -> Self {
    Self {
      table: Table::new(max_table_size),
      max_table_size,
      max_list_size,
      arena: BytesMut::new(),
      table_arena: BytesMut::new(),
    }
  }

  /// Applies a new `SETTINGS_HEADER_TABLE_SIZE` once the peer has acknowledged it.
  pub fn set_max_table_size(&mut self, size: usize) {
    self.max_table_size = size;
    if self.table.max_size() > size {
      self.table.resize(size);
    }
  }

  /// Decodes one complete field block into `out`.
  ///
  /// Returns `Ok(false)` when the fields exceed the header list limit. The block is still
  /// decoded to the end, so the dynamic table stays in step with the peer's encoder.
  ///
  /// # Errors
  ///
  /// Any malformed representation; the connection must then fail with `COMPRESSION_ERROR`.
  pub fn decode(&mut self, block: &Bytes, out: &mut Vec<Field>) -> Result<bool, DecodeError> {
    let mut pos = 0;
    let mut list_size = 0;
    let mut fits = true;
    let mut fields_seen = false;
    while let Some(&byte) = block.get(pos) {
      let field = if byte & 0x80 != 0 {
        let (name, value) = self.entry(integer(block, &mut pos, 7)?)?;
        Field {
          name,
          value,
          sensitive: false,
        }
      } else if byte & 0x40 != 0 {
        let (name, value) = self.table_literal(block, &mut pos)?;
        self.table.insert(name.clone(), value.clone());
        Field {
          name,
          value,
          sensitive: false,
        }
      } else if byte & 0x20 != 0 {
        let size = integer(block, &mut pos, 5)?;
        if fields_seen || size > self.max_table_size {
          return Err(DecodeError::TableSizeUpdate);
        }
        self.table.resize(size);
        continue;
      } else {
        let (name, value) = self.literal(block, &mut pos, 4)?;
        Field {
          name,
          value,
          sensitive: byte & 0x10 != 0,
        }
      };
      fields_seen = true;
      list_size += entry_size(&field.name, &field.value);
      if list_size > self.max_list_size {
        fits = false;
      } else if fits {
        out.push(field);
      }
    }
    Ok(fits)
  }

  fn entry(&self, index: usize) -> Result<(Bytes, Bytes), DecodeError> {
    match index {
      0 => Err(DecodeError::InvalidIndex),
      1..=61 => {
        let (name, value) = STATIC[index - 1];
        Ok((Bytes::from_static(name), Bytes::from_static(value)))
      }
      _ => self
        .table
        .get(index - 62)
        .cloned()
        .ok_or(DecodeError::InvalidIndex),
    }
  }

  fn literal(
    &mut self,
    block: &Bytes,
    pos: &mut usize,
    prefix: u8,
  ) -> Result<(Bytes, Bytes), DecodeError> {
    let name = match integer(block, pos, prefix)? {
      0 => string(block, pos, &mut self.arena)?,
      index => self.entry(index)?.0,
    };
    Ok((name, string(block, pos, &mut self.arena)?))
  }

  /// A literal the table takes, with a name and value of their own.
  fn table_literal(
    &mut self,
    block: &Bytes,
    pos: &mut usize,
  ) -> Result<(Bytes, Bytes), DecodeError> {
    let arena = &mut self.table_arena;
    let mut copy = |raw: &[u8], coded: bool| {
      huffman::string(raw, coded, arena, ARENA_BLOCK).map_err(|_| DecodeError::Huffman)
    };
    let name = match integer(block, pos, 6)? {
      0 => {
        let (range, coded) = raw_string(block, pos)?;
        copy(&block[range], coded)?
      }
      index @ 1..=61 => Bytes::from_static(STATIC[index - 1].0),
      index => {
        let entry = self.table.get(index - 62);
        copy(&entry.ok_or(DecodeError::InvalidIndex)?.0, false)?
      }
    };
    let (range, coded) = raw_string(block, pos)?;
    Ok((name, copy(&block[range], coded)?))
  }
}

fn integer(block: &[u8], pos: &mut usize, prefix: u8) -> Result<usize, DecodeError> {
  let mask = (1u8 << prefix) - 1;
  let first = block.get(*pos).ok_or(DecodeError::Truncated)? & mask;
  *pos += 1;
  if first < mask {
    return Ok(usize::from(first));
  }
  let mut value = usize::from(mask);
  let mut shift = 0;
  loop {
    let byte = *block.get(*pos).ok_or(DecodeError::Truncated)?;
    *pos += 1;
    value += usize::from(byte & 0x7f) << shift;
    if byte & 0x80 == 0 {
      return Ok(value);
    }
    shift += 7;
    if shift > 21 {
      return Err(DecodeError::IntegerOverflow);
    }
  }
}

fn string(block: &Bytes, pos: &mut usize, arena: &mut BytesMut) -> Result<Bytes, DecodeError> {
  let (range, coded) = raw_string(block, pos)?;
  if !coded {
    return Ok(block.slice(range));
  }
  huffman::string(&block[range], true, arena, ARENA_BLOCK).map_err(|_| DecodeError::Huffman)
}

/// Where the next string literal is in `block`, and whether it is Huffman-coded.
fn raw_string(block: &[u8], pos: &mut usize) -> Result<(Range<usize>, bool), DecodeError> {
  let coded = block.get(*pos).ok_or(DecodeError::Truncated)? & 0x80 != 0;
  let len = integer(block, pos, 7)?;
  let start = *pos;
  let end = start
    .checked_add(len)
    .filter(|&end| end <= block.len())
    .ok_or(DecodeError::Truncated)?;
  *pos = end;
  Ok((start..end, coded))
}
