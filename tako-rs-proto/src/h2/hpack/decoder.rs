use std::ops::Range;
use std::sync::LazyLock;

use bytes::Bytes;
use bytes::BytesMut;

use super::DecodeError;
use super::static_table::STATIC;
use super::table::Table;
use crate::fields::Entry;
use crate::fields::Name;
use crate::fields::Section;
use crate::huffman;

/// HPACK decoder for one connection's request field blocks.
#[derive(Debug)]
pub struct Decoder {
  table: Table<Entry>,
  max_table_size: usize,
  max_list_size: usize,
  /// Huffman output: strings are decoded here and split off, so they share one allocation.
  arena: BytesMut,
  /// The values of table entries, whose blocks only hold such values: a small entry would
  /// otherwise keep a whole read buffer or another request's strings alive.
  table_arena: BytesMut,
  /// Boxed so that a connection still fits the allocator's 2 KiB size class.
  last_path: Option<Box<LastPath>>,
}

/// The `:path` last sent outside the table: clients such as nghttp2, Chrome and tonic never
/// index one, though many repeat it.
#[derive(Debug, Default)]
struct LastPath {
  /// All bytes of the field.
  coded: Vec<u8>,
  /// Parsed when it comes a second time, with memory of its own.
  entry: Option<Entry>,
}

/// How a literal `:path` starts that is not to be indexed (static name index 4).
const PATH: u8 = 0x04;
/// A longer path is parsed each time.
const LONGEST_PATH: usize = 128;

/// String bytes one arena allocation holds.
const ARENA_BLOCK: usize = 1024;

/// [`STATIC`], parsed.
static ENTRIES: LazyLock<Vec<Entry>> = LazyLock::new(|| Entry::parse_all(&STATIC));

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
      last_path: None,
    }
  }

  /// Applies a new `SETTINGS_HEADER_TABLE_SIZE` once the peer has acknowledged it.
  pub fn set_max_table_size(&mut self, size: usize) {
    self.max_table_size = size;
    if self.table.max_size() > size {
      self.table.resize(size);
    }
  }

  /// Decodes one complete field block into `section`.
  ///
  /// Returns `Ok(false)` when the fields exceed the header list limit. The block is still
  /// decoded to the end, so the dynamic table stays in step with the peer's encoder.
  ///
  /// # Errors
  ///
  /// Any malformed representation; the connection must then fail with `COMPRESSION_ERROR`.
  pub fn decode(&mut self, block: &Bytes, section: &mut Section) -> Result<bool, DecodeError> {
    let limit = self.max_list_size;
    let mut list_size = 0;
    let mut add = |entry: &Entry, sensitive| {
      list_size += entry.size;
      if list_size <= limit {
        section.push(&entry.field, sensitive);
      }
    };
    let mut pos = 0;
    let mut fields_seen = false;
    while let Some(&byte) = block.get(pos) {
      if byte & 0xe0 == 0x20 {
        let size = integer(block, &mut pos, 5)?;
        if fields_seen || size > self.max_table_size {
          return Err(DecodeError::TableSizeUpdate);
        }
        self.table.resize(size);
        continue;
      }
      fields_seen = true;
      if byte & 0x80 != 0 {
        add(self.entry(integer(block, &mut pos, 7)?)?, false);
        continue;
      }
      let start = pos;
      let last = self.last_path.as_deref();
      let last = last.filter(|last| byte == PATH && block[pos..].starts_with(&last.coded));
      let repeated = last.is_some();
      if let Some(LastPath {
        coded,
        entry: Some(entry),
      }) = last
      {
        pos += coded.len();
        add(entry, false);
        continue;
      }
      let indexed = byte & 0x40 != 0;
      let name = self.name(block, &mut pos, if indexed { 6 } else { 4 })?;
      let mut value = self.value(block, &mut pos, indexed)?;
      if repeated {
        value = Bytes::copy_from_slice(&value);
      }
      let entry = Entry::new(name, value);
      add(&entry, byte & 0xf0 == 0x10);
      if indexed {
        self.table.insert(entry);
      } else if repeated {
        if let Some(last) = &mut self.last_path {
          last.entry = Some(entry);
        }
      } else if byte == PATH {
        self.remember_path(&block[start..pos]);
      }
    }
    Ok(list_size <= limit)
  }

  fn entry(&self, index: usize) -> Result<&Entry, DecodeError> {
    let entry = match index {
      0 => None,
      1..=61 => ENTRIES.get(index - 1),
      _ => self.table.get(index - 62),
    };
    entry.ok_or(DecodeError::InvalidIndex)
  }

  fn remember_path(&mut self, coded: &[u8]) {
    if coded.len() > LONGEST_PATH {
      self.last_path = None;
      return;
    }
    let last = self.last_path.get_or_insert_default();
    last.entry = None;
    last.coded.clear();
    last.coded.extend_from_slice(coded);
  }

  fn name(&mut self, block: &[u8], pos: &mut usize, prefix: u8) -> Result<Name, DecodeError> {
    match integer(block, pos, prefix)? {
      0 => {
        let (range, coded) = raw_string(block, pos)?;
        let raw = &block[range];
        huffman::read(raw, coded, &mut self.arena, ARENA_BLOCK, Name::parse)
          .map_err(|_| DecodeError::Huffman)
      }
      index => Ok(self.entry(index)?.name()),
    }
  }

  /// The value of a literal, `kept` if the table takes it.
  fn value(&mut self, block: &Bytes, pos: &mut usize, kept: bool) -> Result<Bytes, DecodeError> {
    let (range, coded) = raw_string(block, pos)?;
    if !coded && !kept {
      return Ok(block.slice(range));
    }
    let arena = if kept {
      &mut self.table_arena
    } else {
      &mut self.arena
    };
    huffman::string(&block[range], coded, arena, ARENA_BLOCK).map_err(|_| DecodeError::Huffman)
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
