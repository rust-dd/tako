use bytes::Bytes;

use super::static_table;
use super::table::Table;
use super::table::entry_size;

/// Fields whose values rarely repeat, so indexing them would only churn the table.
const NOT_INDEXED: [&[u8]; 6] = [
  b"age",
  b"content-length",
  b"content-range",
  b"etag",
  b"last-modified",
  b"set-cookie",
];

/// HPACK encoder for one connection's response field blocks. It writes raw strings, never
/// Huffman codes: the CPU matters more than the bytes saved.
#[derive(Debug)]
pub struct Encoder {
  table: Table<(Bytes, Bytes)>,
  /// The table order of a field sent before, by a hash of its lengths. Without it each field
  /// would be searched for behind the `date` of every past second.
  hints: [u64; 16],
  /// A `date` is indexed when it is sent again, as most connections see each second once.
  last_date: [u8; 29],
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
      hints: [0; 16],
      last_date: [0; 29],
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
  pub fn begin(&mut self, out: &mut Vec<u8>) {
    if let Some((smallest, last)) = self.pending.take() {
      if smallest < last {
        integer(out, smallest, 5, 0x20);
      }
      integer(out, last, 5, 0x20);
    }
  }

  pub fn status(&mut self, code: u16, out: &mut Vec<u8>) {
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
  pub fn field(&mut self, name: &[u8], value: &[u8], sensitive: bool, out: &mut Vec<u8>) {
    let known = static_table::find(name, value);
    if sensitive {
      literal(out, 0x10, 4, known.map(|(index, _)| index), name, value);
      return;
    }
    if let Some((index, true)) = known {
      integer(out, index, 7, 0x80);
      return;
    }
    let name_index = known.map(|(index, _)| index);
    if !self.is_indexed(name, value) {
      literal(out, 0x00, 4, name_index, name, value);
      return;
    }
    let hint = (name.len() * 7 + value.len()) % self.hints.len();
    if let Some(index) = self.position(name, value, hint) {
      integer(out, 62 + index, 7, 0x80);
      return;
    }
    literal(out, 0x40, 6, name_index, name, value);
    let name = name_index.map_or_else(
      || Bytes::copy_from_slice(name),
      |index| Bytes::from_static(static_table::STATIC[index - 1].0),
    );
    self.table.insert((name, Bytes::copy_from_slice(value)));
    self.hints[hint] = self.table.order(0);
  }

  /// Whether the field belongs in the table.
  fn is_indexed(&mut self, name: &[u8], value: &[u8]) -> bool {
    if name == b"date" && self.last_date != value {
      if let Ok(date) = value.try_into() {
        self.last_date = date;
      }
      return false;
    }
    !NOT_INDEXED.contains(&name) && entry_size(name, value) * 4 <= self.table.max_size()
  }

  fn position(&mut self, name: &[u8], value: &[u8], hint: usize) -> Option<usize> {
    let hinted = self.table.index_of(self.hints[hint]);
    if let Some(index) = hinted
      && let Some((n, v)) = self.table.get(index)
      && n == name
      && v == value
    {
      return hinted;
    }
    let index = self.table.position(name, value)?;
    self.hints[hint] = self.table.order(index);
    Some(index)
  }
}

fn integer(out: &mut Vec<u8>, value: usize, prefix: u8, flags: u8) {
  let max = (1usize << prefix) - 1;
  if value < max {
    out.push(flags | value as u8);
    return;
  }
  out.push(flags | max as u8);
  let mut rest = value - max;
  while rest >= 0x80 {
    out.push((rest & 0x7f) as u8 | 0x80);
    rest >>= 7;
  }
  out.push(rest as u8);
}

fn string(out: &mut Vec<u8>, raw: &[u8]) {
  integer(out, raw.len(), 7, 0x00);
  out.extend_from_slice(raw);
}

fn literal(
  out: &mut Vec<u8>,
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
