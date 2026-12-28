use bytes::BufMut;
use bytes::BytesMut;

use super::static_table;
use crate::huffman;

/// Appends a field section of `:status`, when given, and `fields` as (name, value, sensitive),
/// names lowercase. Static table only, so the prefix is zero; Huffman where it is shorter.
pub fn encode<'a>(
  status: Option<u16>,
  fields: impl IntoIterator<Item = (&'a [u8], &'a [u8], bool)>,
  out: &mut BytesMut,
) {
  out.put_u16(0);
  if let Some(code) = status {
    encode_status(code, out);
  }
  encode_fields(fields, out);
}

/// Appends only the lines of `fields`, which may be kept and copied into later field sections:
/// without a dynamic table a line means the same in each.
pub fn encode_fields<'a>(
  fields: impl IntoIterator<Item = (&'a [u8], &'a [u8], bool)>,
  out: &mut BytesMut,
) {
  for (name, value, sensitive) in fields {
    field(name, value, sensitive, out);
  }
}

fn encode_status(code: u16, out: &mut BytesMut) {
  let index = match code {
    103 => 24,
    200 => 25,
    304 => 26,
    404 => 27,
    503 => 28,
    100 => 63,
    204 => 64,
    206 => 65,
    302 => 66,
    400 => 67,
    403 => 68,
    421 => 69,
    425 => 70,
    500 => 71,
    _ => {
      let digits = [
        b'0' + (code / 100 % 10) as u8,
        b'0' + (code / 10 % 10) as u8,
        b'0' + (code % 10) as u8,
      ];
      integer(out, 24, 4, 0x50);
      string(out, &digits, 7, 0x00);
      return;
    }
  };
  integer(out, index, 6, 0xc0);
}

fn field(name: &[u8], value: &[u8], sensitive: bool, out: &mut BytesMut) {
  let never = if sensitive { 0x20 } else { 0x00 };
  match static_table::find(name, value) {
    Some((index, true)) if !sensitive => integer(out, index, 6, 0xc0),
    Some((index, _)) => {
      integer(out, index, 4, 0x50 | never);
      string(out, value, 7, 0x00);
    }
    None => {
      string(out, name, 3, 0x20 | (never >> 1));
      string(out, value, 7, 0x00);
    }
  }
}

/// A prefixed integer (RFC 7541, section 5.1) under `flags`.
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

/// A string literal with its length under a `prefix`-bit prefix and the Huffman flag above it.
fn string(out: &mut BytesMut, raw: &[u8], prefix: u8, flags: u8) {
  let coded = huffman::encoded_len(raw);
  if coded < raw.len() {
    integer(out, coded, prefix, flags | (1 << prefix));
    huffman::encode(raw, out);
  } else {
    integer(out, raw.len(), prefix, flags);
    out.put_slice(raw);
  }
}
