//! A block: what it holds, and the shortest way to write it.

use super::LONG_MATCH;
use super::Match;
use super::WORD;
use super::bits::Bits;
use super::bits::Code;
use super::head::Head;
use super::huffman;
use super::symbols;
use super::symbols::DISTANCES;
use super::symbols::END_OF_BLOCK;
use super::symbols::LENGTHS;
use super::symbols::LITERALS;

const MAX_TOKENS: usize = 8 * 1024;
/// With fewer, codes of the block's own save less than it takes to send them.
const FEW_TOKENS: usize = 64;
/// Marks a match among the tokens: its distance less 1 and its length less 3 follow.
const MATCH: u32 = 1 << 31;

/// Literals and matches, and how often each symbol occurs in them.
pub(super) struct Block {
  tokens: Box<[u32; MAX_TOKENS]>,
  used: usize,
  literals: [u32; LITERALS],
  distances: [u32; DISTANCES],
}

impl Default for Block {
  fn default() -> Self {
    let tokens = vec![0; MAX_TOKENS].try_into();
    Self {
      tokens: tokens.expect("the length of the block"),
      used: 0,
      literals: [0; LITERALS],
      distances: [0; DISTANCES],
    }
  }
}

/// Puts tokens into a block. Counts them itself, where the compiler can keep the number at hand.
pub(super) struct Fill<'a> {
  block: &'a mut Block,
  used: usize,
}

impl Drop for Fill<'_> {
  fn drop(&mut self) {
    self.block.used = self.used;
  }
}

impl Fill<'_> {
  /// Whether there may be too little room for a match, with the literals that a search for longer
  /// ones puts ahead of it, and for the last bytes of the input.
  #[inline]
  pub(super) fn is_full(&self) -> bool {
    self.used >= MAX_TOKENS - LONG_MATCH - WORD
  }

  #[inline]
  pub(super) fn literal(&mut self, byte: u8) {
    self.block.tokens[self.used % MAX_TOKENS] = byte.into();
    self.block.literals[usize::from(byte)] += 1;
    self.used += 1;
  }

  #[inline]
  pub(super) fn copy(&mut self, found: Match) {
    let len = (found.len - 3) as u8;
    let distance = (found.distance - 1) as u32;
    self.block.tokens[self.used % MAX_TOKENS] = MATCH | distance << 8 | u32::from(len);
    self.block.literals[usize::from(LENGTHS[usize::from(len)].symbol)] += 1;
    self.block.distances[symbols::distance(distance).0] += 1;
    self.used += 1;
  }
}

pub(super) struct Codes {
  pub(super) literals: [Code; LITERALS],
  pub(super) distances: [Code; DISTANCES],
}

/// The codes that every decoder knows (RFC 1951, section 3.2.6).
static FIXED: Codes = {
  let mut lens = [8; LITERALS];
  let mut symbol = 144;
  while symbol < 280 {
    lens[symbol] = if symbol < 256 { 9 } else { 7 };
    symbol += 1;
  }
  Codes {
    literals: huffman::assign(&lens),
    distances: huffman::assign(&[5; DISTANCES]),
  }
};

impl Block {
  /// Empties the block and takes new tokens.
  pub(super) fn fill(&mut self) -> Fill<'_> {
    self.literals = [0; LITERALS];
    self.literals[END_OF_BLOCK] = 1;
    self.distances = [0; DISTANCES];
    Fill {
      block: self,
      used: 0,
    }
  }

  /// Appends the block, which stands for `data`, to `out`. Leaves less than a byte in `bits`.
  pub(super) fn write(&self, data: &[u8], last: bool, bits: &mut Bits, out: &mut Vec<u8>) {
    let own = (self.used >= FEW_TOKENS).then(|| {
      let codes = Codes {
        literals: huffman::codes(&self.literals, 15),
        distances: huffman::codes(&self.distances, 15),
      };
      let head = Head::new(&codes);
      let cost = head.cost() + self.cost(&codes);
      (codes, head, cost)
    });
    let fixed = self.cost(&FIXED);
    let own = own.filter(|(.., cost)| *cost < fixed);

    let cost = own.as_ref().map_or(fixed, |(.., cost)| *cost) + self.extra_bits();
    if u16::try_from(data.len()).is_ok() && cost > 8 * (data.len() as u32 + STORED_HEAD) {
      return stored(data, last, bits, out);
    }

    bits.put(last.into(), 1);
    let from = out.len();
    out.resize(from + (bits.len + cost) as usize / 8 + 16, 0);
    let room = &mut out[from..];
    let written = if let Some((codes, head, _)) = &own {
      bits.put(0b10, 2);
      let head = head.write(bits, room);
      head + self.code(codes, bits, &mut room[head..])
    } else {
      bits.put(0b01, 2);
      self.code(&FIXED, bits, room)
    };
    out.truncate(from + written);
  }

  /// How many bits the symbols take in `codes`.
  fn cost(&self, codes: &Codes) -> u32 {
    let cost = |(count, code): (&u32, &Code)| count * u32::from(code.len);
    let literals = self.literals.iter().zip(&codes.literals).map(cost);
    let distances = self.distances.iter().zip(&codes.distances).map(cost);
    literals.sum::<u32>() + distances.sum::<u32>()
  }

  /// How many bits come after the symbols, whatever the codes.
  fn extra_bits(&self) -> u32 {
    let lengths = self.literals.iter().enumerate().skip(END_OF_BLOCK);
    let lengths = lengths.map(|(symbol, count)| count * symbols::length_extra(symbol));
    let distances = self.distances.iter().enumerate();
    let distances = distances.map(|(symbol, count)| count * symbols::distance_extra(symbol));
    lengths.sum::<u32>() + distances.sum::<u32>()
  }

  fn code(&self, codes: &Codes, bits: &mut Bits, out: &mut [u8]) -> usize {
    let mut at = 0;
    let mut now = *bits;
    for &token in &self.tokens[..self.used] {
      // Room for one more token, which takes at most 48 bits.
      if now.len > 15 {
        at += now.write(&mut out[at..]);
      }
      if token & MATCH == 0 {
        now.code(codes.literals[(token & 0xff) as usize]);
        continue;
      }
      let length = LENGTHS[(token & 0xff) as usize];
      now.code(codes.literals[usize::from(length.symbol)]);
      now.put(length.extra.into(), length.extra_bits.into());
      let distance = (token ^ MATCH) >> 8;
      let (symbol, extra_bits) = symbols::distance(distance);
      now.code(codes.distances[symbol]);
      now.put(distance & ((1 << extra_bits) - 1), extra_bits);
    }
    at += now.write(&mut out[at..]);
    now.code(codes.literals[END_OF_BLOCK]);
    at += now.write(&mut out[at..]);
    *bits = now;
    at
  }
}

/// Bytes ahead of the data of a stored block, at most.
const STORED_HEAD: u32 = 5;

/// Appends `data`, of at most 65,535 bytes, as it is.
pub(super) fn stored(data: &[u8], last: bool, bits: &mut Bits, out: &mut Vec<u8>) {
  bits.put(last.into(), 3);
  bits.align(out);
  let len = data.len() as u16;
  out.extend_from_slice(&len.to_le_bytes());
  out.extend_from_slice(&(!len).to_le_bytes());
  out.extend_from_slice(data);
}
