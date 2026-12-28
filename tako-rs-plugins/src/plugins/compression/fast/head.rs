//! The lengths of a block's own codes, as they go ahead of its content (RFC 1951, section 3.2.7).

use super::bits::Bits;
use super::bits::Code;
use super::block::Codes;
use super::huffman;
use super::symbols::DISTANCES;
use super::symbols::LITERALS;

const SYMBOLS: usize = 19;
const ORDER: [usize; SYMBOLS] = [
  16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// A code length, or a run of one with its length in the extra bits.
#[derive(Clone, Copy, Default)]
struct Run {
  symbol: u8,
  extra: u8,
}

impl Run {
  fn extra_bits(self) -> u32 {
    match self.symbol {
      16 => 2,
      17 => 3,
      18 => 7,
      _ => 0,
    }
  }
}

pub(super) struct Head {
  runs: [Run; LITERALS + DISTANCES],
  used: usize,
  codes: [Code; SYMBOLS],
  literals: usize,
  distances: usize,
  ordered: usize,
}

impl Head {
  pub(super) fn new(codes: &Codes) -> Self {
    let literals = used(&codes.literals, 257);
    let distances = used(&codes.distances, 1);
    let mut lens = [0; LITERALS + DISTANCES];
    let all = codes.literals[..literals]
      .iter()
      .chain(&codes.distances[..distances]);
    for (len, code) in lens.iter_mut().zip(all) {
      *len = code.len as u8;
    }

    let mut runs = [Run::default(); LITERALS + DISTANCES];
    let mut used = 0;
    let mut counts = [0; SYMBOLS];
    let mut before = None;
    let mut lens = &lens[..literals + distances];
    while let Some(&len) = lens.first() {
      let same = lens.iter().take_while(|&&next| next == len).count();
      let (symbol, extra, covered) = match same {
        11.. if len == 0 => (18, same.min(138) - 11, same.min(138)),
        3.. if len == 0 => (17, same - 3, same),
        3.. if before == Some(len) => (16, same.min(6) - 3, same.min(6)),
        _ => (len, 0, 1),
      };
      runs[used] = Run {
        symbol,
        extra: extra as u8,
      };
      used += 1;
      counts[usize::from(symbol)] += 1;
      before = Some(len);
      lens = &lens[covered..];
    }

    let codes = huffman::codes(&counts, 7);
    let ordered = ORDER.iter().rposition(|&symbol| codes[symbol].len > 0);
    Self {
      runs,
      used,
      codes,
      literals,
      distances,
      ordered: ordered.map_or(4, |last| (last + 1).max(4)),
    }
  }

  /// How many bits [`write`](Self::write) takes.
  pub(super) fn cost(&self) -> u32 {
    let runs = self.runs[..self.used].iter();
    let runs =
      runs.map(|run| u32::from(self.codes[usize::from(run.symbol)].len) + run.extra_bits());
    14 + 3 * self.ordered as u32 + runs.sum::<u32>()
  }

  pub(super) fn write(&self, bits: &mut Bits, out: &mut [u8]) -> usize {
    bits.put(self.literals as u32 - 257, 5);
    bits.put(self.distances as u32 - 1, 5);
    bits.put(self.ordered as u32 - 4, 4);
    let mut at = 0;
    for &symbol in &ORDER[..self.ordered] {
      bits.put(self.codes[symbol].len.into(), 3);
      at += bits.write(&mut out[at..]);
    }
    for run in &self.runs[..self.used] {
      bits.code(self.codes[usize::from(run.symbol)]);
      bits.put(run.extra.into(), run.extra_bits());
      at += bits.write(&mut out[at..]);
    }
    at
  }
}

/// How many of `codes` have to be named, `least` or up to the last one in use.
fn used(codes: &[Code], least: usize) -> usize {
  let last = codes.iter().rposition(|code| code.len > 0);
  last.map_or(least, |last| (last + 1).max(least))
}
