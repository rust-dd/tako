use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;

use super::static_table;
use super::table::Table;
use super::table::entry_size;

/// Fields whose values rarely repeat, so indexing them would only churn the table.
const NOT_INDEXED: [&[u8]; 7] = [
  b"age",
  b"content-length",
  b"content-range",
  b"date",
  b"etag",
  b"last-modified",
  b"set-cookie",
];

/// HPACK encoder for one connection's response field blocks. It writes raw strings, never
/// Huffman codes: the CPU matters more than the bytes saved.
#[derive(Debug)]
pub struct Encoder {
  table: Table,
  cap: usize,
  pending: Option<(usize, usize)>,
}

impl Encoder {
  /// `cap` bounds the table regardless of how large the peer allows it to be.
  #[must_use]
  pub fn new(cap: usize) -> Self {
    let size = cap.min(4096);
    Self {
      table: Table::new(size),
      cap,
      pending: (size < 4096).then_some((size, size)),
    }
  }

  /// Applies the peer's `SETTINGS_HEADER_TABLE_SIZE`.
  pub fn set_max_table_size(&mut self, peer_max: usize) {
    let size = peer_max.min(self.cap);
    if size == self.table.max_size() {
      return;
    }
    self.table.resize(size);
    self.pending = Some(match self.pending {
      Some((smallest, _)) => (smallest.min(size), size),
      None => (size, size),
    });
  }

  /// Starts a field block, signalling any table size change first (RFC 7541, section 4.2).
  pub fn begin(&mut self, out: &mut BytesMut) {
    if let Some((smallest, last)) = self.pending.take() {
      if smallest < last {
        integer(out, smallest, 5, 0x20);
      }
      integer(out, last, 5, 0x20);
    }
  }

  pub fn status(&mut self, code: u16, out: &mut BytesMut) {
    let index = match code {
      200 => 8,
      204 => 9,
      206 => 10,
      304 => 11,
      400 => 12,
      404 => 13,
      500 => 14,
      _ => {
        let digits = [
          b'0' + (code / 100 % 10) as u8,
          b'0' + (code / 10 % 10) as u8,
          b'0' + (code % 10) as u8,
        ];
        integer(out, 8, 4, 0x00);
        string(out, &digits);
        return;
      }
    };
    integer(out, index, 7, 0x80);
  }

  /// Encodes one field; `name` must already be lowercase.
  pub fn field(&mut self, name: &[u8], value: &[u8], sensitive: bool, out: &mut BytesMut) {
    let known = static_table::find(name, value);
    if sensitive {
      literal(out, 0x10, 4, known.map(|(index, _)| index), name, value);
      return;
    }
    if let Some((index, true)) = known {
      integer(out, index, 7, 0x80);
      return;
    }
    if let Some(position) = self.table.position(name, value) {
      integer(out, 62 + position, 7, 0x80);
      return;
    }
    let name_index = known.map(|(index, _)| index);
    if NOT_INDEXED.contains(&name) || entry_size(name, value) * 4 > self.table.max_size() {
      literal(out, 0x00, 4, name_index, name, value);
      return;
    }
    literal(out, 0x40, 6, name_index, name, value);
    self
      .table
      .insert(Bytes::copy_from_slice(name), Bytes::copy_from_slice(value));
  }
}

fn integer(out: &mut BytesMut, value: usize, prefix: u8, flags: u8) {
  let max = (1usize << prefix) - 1;
  if value < max {
    out.put_u8(flags | value as u8);
    return;
  }
  out.put_u8(flags | max as u8);
  let mut rest = value - max;
  while rest >= 0x80 {
    out.put_u8((rest & 0x7f) as u8 | 0x80);
    rest >>= 7;
  }
  out.put_u8(rest as u8);
}

fn string(out: &mut BytesMut, raw: &[u8]) {
  integer(out, raw.len(), 7, 0x00);
  out.put_slice(raw);
}

fn literal(
  out: &mut BytesMut,
  flags: u8,
  prefix: u8,
  name_index: Option<usize>,
  name: &[u8],
  value: &[u8],
) {
  if let Some(index) = name_index {
    integer(out, index, prefix, flags);
  } else {
    integer(out, 0, prefix, flags);
    string(out, name);
  }
  string(out, value);
}
