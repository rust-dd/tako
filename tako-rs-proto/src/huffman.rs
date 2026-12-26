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

const LEAF: u16 = 0x8000;
const EMIT: u32 = 1 << 16;
const ACCEPT: u32 = 1 << 17;
const FAIL: u32 = 1 << 18;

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

const fn tree() -> [[u16; 2]; 256] {
  let codes = codes();
  let mut nodes = [[0u16; 2]; 256];
  let mut count = 1;
  let mut sym = 0;
  while sym < 257 {
    let len = LENGTHS[sym] as u32;
    let mut node = 0;
    let mut bit = 0;
    while bit < len {
      let side = ((codes[sym] >> (len - 1 - bit)) & 1) as usize;
      if bit + 1 == len {
        nodes[node][side] = LEAF | sym as u16;
      } else {
        if nodes[node][side] == 0 {
          nodes[node][side] = count;
          count += 1;
        }
        node = nodes[node][side] as usize;
      }
      bit += 1;
    }
    sym += 1;
  }
  nodes
}

/// One transition per (state, nibble): next state in the low byte, emitted symbol in the
/// second, then the `EMIT`, `ACCEPT` and `FAIL` flags.
const fn transitions() -> [u32; 256 * 16] {
  let nodes = tree();
  let mut accepting = [false; 256];
  let mut node = 0;
  let mut depth = 0;
  while depth < 8 {
    accepting[node] = true;
    node = nodes[node][1] as usize;
    depth += 1;
  }
  let mut table = [0u32; 256 * 16];
  let mut state = 0;
  while state < 256 {
    let mut nibble = 0;
    while nibble < 16 {
      let mut node = state;
      let mut entry = 0;
      let mut bit = 0;
      while bit < 4 {
        let child = nodes[node][(nibble >> (3 - bit)) & 1];
        if child & LEAF == 0 {
          node = child as usize;
        } else if child & !LEAF == 256 {
          entry |= FAIL;
          break;
        } else {
          entry |= EMIT | (((child & 0xff) as u32) << 8);
          node = 0;
        }
        bit += 1;
      }
      if accepting[node] {
        entry |= ACCEPT;
      }
      table[state * 16 + nibble] = entry | node as u32;
      nibble += 1;
    }
    state += 1;
  }
  table
}

static TRANSITIONS: [u32; 256 * 16] = transitions();

/// Bytes `len` coded ones may decode to; the shortest code takes 5 bits.
const fn decoded_room(len: usize) -> usize {
  len * 8 / 5 + 1
}

/// Appends the Huffman-decoded `src` to `out`.
fn decode(src: &[u8], out: &mut BytesMut) -> Result<(), InvalidHuffman> {
  out.reserve(decoded_room(src.len()));
  let mut state = 0;
  let mut accept = true;
  for &byte in src {
    for nibble in [byte >> 4, byte & 0xf] {
      let entry = TRANSITIONS[state * 16 + nibble as usize];
      if entry & FAIL != 0 {
        return Err(InvalidHuffman);
      }
      if entry & EMIT != 0 {
        out.put_u8((entry >> 8) as u8);
      }
      state = (entry & 0xff) as usize;
      accept = entry & ACCEPT != 0;
    }
  }
  if accept { Ok(()) } else { Err(InvalidHuffman) }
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
  let room = if coded {
    decoded_room(raw.len())
  } else {
    raw.len()
  };
  if arena.capacity() < room && !arena.try_reclaim(room) {
    *arena = BytesMut::with_capacity(room.max(block));
  }
  if !coded {
    arena.extend_from_slice(raw);
  } else if let Err(invalid) = decode(raw, arena) {
    arena.clear();
    return Err(invalid);
  }
  Ok(arena.split().freeze())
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
