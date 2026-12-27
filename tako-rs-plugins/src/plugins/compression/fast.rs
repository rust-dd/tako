//! DEFLATE (RFC 1951) in one pass with the fixed Huffman codes, as zlib's fastest level works, for
//! bodies in memory and for streams. A new body needs no reset, as the state of the last one cannot
//! do harm.

mod stream;

pub(super) use stream::Stream;

const SLOT_BITS: u32 = 13;
const WINDOW: usize = 32 * 1024;
const MIN_MATCH: usize = 4;
const MAX_MATCH: usize = 258;

/// Where four bytes of each hash were last seen, in positions counted on from body to body. It
/// holds no byte of a body, and an entry only says where in the current one to look.
pub(super) struct Encoder {
  seen: Box<[u32; 1 << SLOT_BITS]>,
  start: u32,
}

impl Default for Encoder {
  fn default() -> Self {
    let seen = vec![0; 1 << SLOT_BITS].try_into();
    Self {
      seen: seen.expect("the length of the table"),
      start: 0,
    }
  }
}

impl Encoder {
  /// Appends `data` to `out` as a whole DEFLATE stream.
  pub(super) fn deflate(&mut self, data: &[u8], out: &mut Vec<u8>) {
    let before = out.len();
    let mut bits = Bits::default();
    bits.put(LAST_BLOCK);
    let mut bits = self.code(data, 0, bits, out);
    bits.put(END_OF_BLOCK);
    bits.align(out);
    self.start = self.start.wrapping_add(data.len() as u32);

    // What does not compress would grow by up to an eighth.
    let blocks = data.len().div_ceil(STORED_MAX).max(1);
    if out.len() - before > data.len() + STORED_HEAD * blocks {
      out.truncate(before);
      store(data, out);
    }
  }

  /// Codes `data[at..]`, whose matches may start anywhere in `data`. Leaves less than a byte in
  /// the bits it returns.
  #[inline]
  fn code(&mut self, data: &[u8], mut at: usize, mut bits: Bits, out: &mut Vec<u8>) -> Bits {
    while let Some(bytes) = data[at..].first_chunk::<MIN_MATCH>() {
      let position = self.start.wrapping_add(at as u32);
      let slot = &mut self.seen[hash(*bytes)];
      let distance = position.wrapping_sub(*slot) as usize;
      *slot = position;
      // Any entry will do: it counts only if it leads to the same bytes within this body.
      if distance.wrapping_sub(1) < at.min(WINDOW)
        && data[at - distance..].first_chunk::<MIN_MATCH>() == Some(bytes)
      {
        let end = data.len().min(at + MAX_MATCH);
        let next = at + MIN_MATCH;
        let len = MIN_MATCH + common(&data[next - distance..], &data[next..end]);
        bits.put(LENGTHS[usize::from((len - 3) as u8)]);
        bits.put(distance_code(distance as u32));
        at += len;
        // One position inside the match, near its end, finds what a longer match would hide.
        if let Some(bytes) = data[at - 2..].first_chunk::<MIN_MATCH>() {
          self.seen[hash(*bytes)] = self.start.wrapping_add((at - 2) as u32);
        }
      } else {
        bits.put(LITERALS[usize::from(bytes[0])]);
        at += 1;
      }
      // Room for one more match, which takes at most 31 bits.
      if bits.len > 32 {
        bits.flush(out);
      }
    }
    bits.flush(out);
    for &byte in &data[at..] {
      bits.put(LITERALS[usize::from(byte)]);
    }
    bits.flush(out);
    bits
  }
}

fn hash(bytes: [u8; MIN_MATCH]) -> usize {
  (u32::from_le_bytes(bytes).wrapping_mul(0x9E37_79B1) >> (32 - SLOT_BITS)) as usize
}

/// How many bytes `a` and `b` have in common at their start.
fn common(a: &[u8], b: &[u8]) -> usize {
  let (words, _) = b.as_chunks::<8>();
  for (i, (x, y)) in a.as_chunks::<8>().0.iter().zip(words).enumerate() {
    let differ = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
    if differ != 0 {
      return 8 * i + (differ.trailing_zeros() / 8) as usize;
    }
  }
  let done = 8 * words.len();
  let rest = a[done..].iter().zip(&b[done..]);
  done + rest.take_while(|(x, y)| x == y).count()
}

/// Bytes ahead of each stored block, the most of them that one can hold.
const STORED_HEAD: usize = 5;
const STORED_MAX: usize = u16::MAX as usize;

fn store(data: &[u8], out: &mut Vec<u8>) {
  let mut blocks = data.chunks(STORED_MAX).peekable();
  while let Some(block) = blocks.next() {
    out.push(u8::from(blocks.peek().is_none()));
    stored(block, out);
  }
}

/// A stored block after its first byte.
fn stored(block: &[u8], out: &mut Vec<u8>) {
  let len = block.len() as u16;
  out.extend_from_slice(&len.to_le_bytes());
  out.extend_from_slice(&(!len).to_le_bytes());
  out.extend_from_slice(block);
}

const END_OF_BLOCK: Code = symbol(256);

/// The start of a block with the fixed codes, one that others follow and the last one.
const BLOCK: Code = Code {
  bits: 0b010,
  len: 3,
};
const LAST_BLOCK: Code = Code {
  bits: 0b011,
  len: 3,
};

/// Bits on their way out, the first of them lowest.
#[derive(Clone, Copy, Default)]
struct Bits {
  word: u64,
  len: u32,
}

impl Bits {
  #[inline]
  fn put(&mut self, code: Code) {
    self.word |= u64::from(code.bits) << self.len;
    self.len += code.len;
  }

  /// Writes out the whole bytes there are, which must be fewer than eight.
  #[inline]
  fn flush(&mut self, out: &mut Vec<u8>) {
    let whole = self.len / 8;
    let end = out.len() + whole as usize;
    // All eight go out and the rest is cut off again: a copy of fixed size is a single store.
    out.extend_from_slice(&self.word.to_le_bytes());
    out.truncate(end);
    self.word >>= 8 * whole;
    self.len %= 8;
  }

  /// Writes out all there is, up to a whole byte.
  fn align(&mut self, out: &mut Vec<u8>) {
    self.len = self.len.next_multiple_of(8);
    self.flush(out);
  }
}

#[derive(Clone, Copy)]
struct Code {
  bits: u32,
  len: u32,
}

/// The fixed code of a literal or length symbol (RFC 1951, section 3.2.6).
const fn symbol(symbol: u32) -> Code {
  let (code, len) = match symbol {
    0..144 => (0x30 + symbol, 8),
    144..256 => (0x190 + symbol - 144, 9),
    256..280 => (symbol - 256, 7),
    _ => (0xC0 + symbol - 280, 8),
  };
  Code {
    bits: reversed(code, len),
    len,
  }
}

/// Huffman codes go out with their highest bit first.
const fn reversed(code: u32, len: u32) -> u32 {
  code.reverse_bits() >> (32 - len)
}

static LITERALS: [Code; 256] = {
  let mut codes = [symbol(0); 256];
  let mut byte = 0;
  while byte < codes.len() {
    codes[byte] = symbol(byte as u32);
    byte += 1;
  }
  codes
};

/// The symbol of each match length less 3, with its extra bits (RFC 1951, section 3.2.5).
static LENGTHS: [Code; 256] = {
  let mut codes = [symbol(285); 256];
  let mut length = 0;
  while length < 255 {
    codes[length as usize] = if length < 8 {
      symbol(257 + length)
    } else {
      let extra = length.ilog2() - 2;
      let code = symbol(257 + 4 * extra + (length >> extra));
      Code {
        bits: code.bits | (length & ((1 << extra) - 1)) << code.len,
        len: code.len + extra,
      }
    };
    length += 1;
  }
  codes
};

/// The symbol of a match distance, with its extra bits.
#[inline]
fn distance_code(distance: u32) -> Code {
  let distance = distance - 1;
  if distance < 4 {
    return Code {
      bits: reversed(distance, 5),
      len: 5,
    };
  }
  let extra = distance.ilog2() - 1;
  let code = reversed(2 * extra + (distance >> extra), 5);
  Code {
    bits: code | (distance & ((1 << extra) - 1)) << 5,
    len: 5 + extra,
  }
}

/// The checksum at the end of a zlib stream (RFC 1950), `sum` being that of the data before.
pub(super) fn adler32(sum: u32, data: &[u8]) -> u32 {
  const PRIME: u32 = 65_521;
  let (mut a, mut b) = (sum & 0xffff, sum >> 16);
  // The most bytes `b` can take in before it overflows.
  for chunk in data.chunks(5552) {
    for &byte in chunk {
      a += u32::from(byte);
      b += a;
    }
    a %= PRIME;
    b %= PRIME;
  }
  b << 16 | a
}
