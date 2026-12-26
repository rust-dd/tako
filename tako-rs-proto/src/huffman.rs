//! The Huffman code HPACK and QPACK share (RFC 7541, Appendix B; RFC 9204, section 4.1.2).

use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;

/// The input is not a valid Huffman string: an EOS symbol, or padding that is too long or not
/// all ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InvalidHuffman;

/// Code lengths, symbol 256 being EOS. The code is canonical, so the lengths alone define it.
const LENGTHS: [u8; 257] = [
  13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 30, 28,
  28, 28, 28, 28, 28, 28, 28, 28, 6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6, 5, 5, 5,
  6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10, 13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
  7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6, 15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6, 6, 5, 6,
  7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28, 20, 22, 20, 20, 22, 22, 22, 23, 22, 23, 23, 23,
  23, 23, 24, 23, 24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24, 22, 21, 20, 22,
  22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23, 21, 21, 22, 21, 23, 22, 23, 23, 20, 22, 22, 22,
  23, 22, 22, 23, 26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25, 19, 21, 26, 27,
  27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27, 20, 24, 20, 21, 22, 21, 21, 23, 22, 22, 25, 25,
  24, 24, 26, 23, 26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26, 30,
];

const fn codes() -> [u32; 257] {
  let mut codes = [0; 257];
  let mut code = 0;
  let mut len = 1;
  while len <= 30 {
    let mut sym = 0;
    while sym < 257 {
      if LENGTHS[sym] == len {
        codes[sym] = code;
        code += 1;
      }
      sym += 1;
    }
    code <<= 1;
    len += 1;
  }
  codes
}

/// Index width of [`SHORT`]: letters, digits and most punctuation have shorter codes, and many
/// pairs of them fit together.
const SHORT_BITS: u32 = 11;

/// What each prefix starts with: one or two symbols in the low bytes, then how many, then the bits
/// they take; 0 when the code is longer.
static SHORT: [u32; 1 << SHORT_BITS] = short();

const fn short() -> [u32; 1 << SHORT_BITS] {
  let codes = codes();
  let mut one = [0; 1 << SHORT_BITS];
  let mut sym = 0;
  while sym < 256 {
    let len = LENGTHS[sym] as u32;
    if len <= SHORT_BITS {
      let first = codes[sym] << (SHORT_BITS - len);
      let mut rest = 0;
      while rest < 1 << (SHORT_BITS - len) {
        one[(first + rest) as usize] = sym as u32 | 1 << 16 | len << 24;
        rest += 1;
      }
    }
    sym += 1;
  }
  let mut table = one;
  let mut prefix = 0;
  while prefix < one.len() {
    let first = one[prefix];
    let second = one[(prefix << (first >> 24)) & (one.len() - 1)];
    let len = (first >> 24) + (second >> 24);
    if first != 0 && second != 0 && len <= SHORT_BITS {
      table[prefix] = first & 0xff | (second & 0xff) << 8 | 2 << 16 | len << 24;
    }
    prefix += 1;
  }
  table
}

/// Symbols in the order of their codes, and for each code length its first code and the place of
/// that code's symbol.
static LONG: ([u16; 257], [(u32, u32); 32]) = long();

const fn long() -> ([u16; 257], [(u32, u32); 32]) {
  let codes = codes();
  let mut symbols = [0; 257];
  let mut firsts = [(0, 0); 32];
  let mut place = 0;
  let mut len = 1;
  while len < firsts.len() {
    firsts[len] = (0, place);
    let mut sym = 0;
    while sym < 257 {
      if LENGTHS[sym] as usize == len {
        if firsts[len].1 == place {
          firsts[len].0 = codes[sym];
        }
        symbols[place as usize] = sym as u16;
        place += 1;
      }
      sym += 1;
    }
    len += 1;
  }
  (symbols, firsts)
}

/// The symbol `acc` starts with, whose code is longer than `SHORT_BITS`, and that code's length;
/// `None` for EOS.
#[cold]
fn long_code(acc: u64) -> Option<(u8, u32)> {
  let (symbols, firsts) = &LONG;
  (SHORT_BITS + 1..=30).find_map(|len| {
    let (first, place) = firsts[len as usize];
    let count = firsts[len as usize + 1].1 - place;
    let offset = ((acc >> (64 - len)) as u32).checked_sub(first)?;
    let symbol = symbols
      .get((place + offset) as usize)
      .filter(|_| offset < count)?;
    Some((u8::try_from(*symbol).ok()?, len))
  })
}

/// Room to decode `len` coded bytes: the shortest code takes 5 bits, and symbols are written in
/// pairs even when one is left.
const fn decoded_room(len: usize) -> usize {
  len * 8 / 5 + 2
}

/// Decodes `src` into the empty `out`.
fn decode(src: &[u8], out: &mut BytesMut) -> Result<(), InvalidHuffman> {
  out.resize(decoded_room(src.len()), 0);
  let mut at = 0;
  let mut rest = src;
  // The next `bits` coded bits, from the top.
  let mut acc = 0u64;
  let mut bits = 0;
  loop {
    if bits < 30 {
      if let Some(word) = rest.first_chunk::<8>() {
        // Bits past the whole bytes counted here are read again, onto themselves.
        acc |= u64::from_be_bytes(*word) >> bits;
        let bytes = (63 - bits) / 8;
        rest = &rest[bytes as usize..];
        bits += bytes * 8;
      } else {
        while bits <= 56
          && let Some((&byte, more)) = rest.split_first()
        {
          acc |= u64::from(byte) << (56 - bits);
          bits += 8;
          rest = more;
        }
      }
    }
    let entry = SHORT[(acc >> (64 - SHORT_BITS)) as usize];
    let len = entry >> 24;
    if entry != 0 && len <= bits {
      out[at..at + 2].copy_from_slice(&(entry as u16).to_le_bytes());
      at += (entry >> 16 & 0xff) as usize;
      acc <<= len;
      bits -= len;
      continue;
    }
    // Only padding is left: less than a byte, all ones.
    if bits < 8 && acc == !(u64::MAX >> bits) {
      break;
    }
    let (symbol, len) = if entry == 0 {
      long_code(acc).ok_or(InvalidHuffman)?
    } else {
      let symbol = entry as u8;
      (symbol, u32::from(LENGTHS[usize::from(symbol)]))
    };
    bits = bits.checked_sub(len).ok_or(InvalidHuffman)?;
    out[at] = symbol;
    at += 1;
    acc <<= len;
  }
  out.truncate(at);
  Ok(())
}

/// Copies a field string into `arena`, decoded if it is `coded`, and splits it off. Strings share
/// blocks of at least `block` bytes, so most need no allocation.
pub(crate) fn string(
  raw: &[u8],
  coded: bool,
  arena: &mut BytesMut,
  block: usize,
) -> Result<Bytes, InvalidHuffman> {
  if raw.is_empty() {
    return Ok(Bytes::new());
  }
  if coded {
    decode_into(raw, arena, block)?;
  } else {
    reserve(arena, raw.len(), block);
    arena.extend_from_slice(raw);
  }
  Ok(arena.split().freeze())
}

/// Calls `read` with a field string, for which `arena` only lends room if it is `coded`.
pub(crate) fn read<R>(
  raw: &[u8],
  coded: bool,
  arena: &mut BytesMut,
  block: usize,
  read: impl FnOnce(&[u8]) -> R,
) -> Result<R, InvalidHuffman> {
  if !coded {
    return Ok(read(raw));
  }
  decode_into(raw, arena, block)?;
  let result = read(arena);
  arena.clear();
  Ok(result)
}

fn decode_into(raw: &[u8], arena: &mut BytesMut, block: usize) -> Result<(), InvalidHuffman> {
  reserve(arena, decoded_room(raw.len()), block);
  decode(raw, arena).inspect_err(|_| arena.clear())
}

/// Makes room in the empty `arena`, in what is left of its block or else in a new one.
fn reserve(arena: &mut BytesMut, room: usize, block: usize) {
  if arena.capacity() < room && !arena.try_reclaim(room) {
    *arena = BytesMut::with_capacity(room.max(block));
  }
}

static CODES: [u32; 257] = codes();

/// Bytes the Huffman code of `src` takes, padding included.
pub(crate) fn encoded_len(src: &[u8]) -> usize {
  let bits = src
    .iter()
    .map(|&byte| usize::from(LENGTHS[usize::from(byte)]))
    .sum::<usize>();
  bits.div_ceil(8)
}

/// Appends the Huffman code of `src`, padded to a byte with the most significant bits of EOS.
pub(crate) fn encode(src: &[u8], out: &mut BytesMut) {
  let mut acc = 0u64;
  let mut bits = 0;
  for &byte in src {
    let len = u32::from(LENGTHS[usize::from(byte)]);
    acc = (acc << len) | u64::from(CODES[usize::from(byte)]);
    bits += len;
    while bits >= 8 {
      bits -= 8;
      out.put_u8((acc >> bits) as u8);
    }
  }
  if bits > 0 {
    out.put_u8(((acc << (8 - bits)) | (0xff >> bits)) as u8);
  }
}
