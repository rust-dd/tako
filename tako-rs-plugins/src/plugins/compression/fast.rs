//! DEFLATE (RFC 1951) at the fastest level, for bodies in memory and for streams: a search that
//! looks at two places for each match, and Huffman codes made for each block. A new body needs no
//! reset, as the state of the last one cannot do harm.

mod bits;
mod block;
mod head;
mod huffman;
mod stream;
mod symbols;

use std::cell::RefCell;

use bits::Bits;
use block::Block;
pub(super) use stream::Stream;

const SLOT_BITS: u32 = 12;
const WINDOW: usize = 32 * 1024;
const MIN_MATCH: usize = 5;
const MAX_MATCH: usize = 258;
/// A match of this length is taken without a look for a longer one at the next byte.
const LONG_MATCH: usize = 16;

thread_local! {
  // Filled anew for each block, so that all streams of a thread can share it.
  static BLOCK: RefCell<Block> = RefCell::default();
}

/// Where the bytes of each hash were seen the last two times, in positions counted on from body to
/// body. It holds no byte of a body, and an entry only says where in the current one to look.
pub(super) struct Encoder {
  seen: Box<[[u32; 2]; 1 << SLOT_BITS]>,
  start: u32,
}

impl Default for Encoder {
  fn default() -> Self {
    let seen = vec![[0; 2]; 1 << SLOT_BITS].try_into();
    Self {
      seen: seen.expect("the length of the table"),
      start: 0,
    }
  }
}

/// Bytes that also stand `distance` further back.
#[derive(Clone, Copy)]
struct Match {
  len: usize,
  distance: usize,
}

impl Encoder {
  /// Appends `data` to `out` as a whole DEFLATE stream.
  pub(super) fn deflate(&mut self, data: &[u8], out: &mut Vec<u8>) {
    let mut bits = Bits::default();
    self.blocks(data, 0, true, &mut bits, out);
    bits.align(out);
    self.start = self.start.wrapping_add(data.len() as u32);
  }

  /// Appends `data[at..]` in blocks, the last of which ends the stream if this is its `end`.
  fn blocks(&mut self, data: &[u8], mut at: usize, end: bool, bits: &mut Bits, out: &mut Vec<u8>) {
    BLOCK.with_borrow_mut(|block| {
      loop {
        let from = at;
        at = self.scan(data, from, block);
        let last = at == data.len();
        block.write(&data[from..at], last && end, bits, out);
        if last {
          break;
        }
      }
    });
  }

  /// Fills `block` with the start of `data[at..]`, whose matches may lie anywhere before, and
  /// returns where it stopped.
  fn scan(&mut self, data: &[u8], mut at: usize, block: &mut Block) -> usize {
    let mut symbols = block.fill();
    while at + WORD <= data.len() {
      if symbols.is_full() {
        return at;
      }
      let near = self.look(data, at, MIN_MATCH);
      if near == NOWHERE {
        symbols.literal(data[at]);
        at += 1;
        continue;
      }
      let mut found = longest(data, at, near);
      // A longer match one byte on is worth a literal.
      while found.len < LONG_MATCH {
        let near = self.look(data, at + 1, found.len + 1);
        if near == NOWHERE {
          break;
        }
        let next = longest(data, at + 1, near);
        if next.len <= found.len {
          break;
        }
        symbols.literal(data[at]);
        at += 1;
        found = next;
      }
      symbols.copy(found);
      at += found.len;
      // One position inside the match, near its end, finds what a longer match would hide.
      if data.len() - at + 2 >= WORD {
        self.note(data, at - 2);
      }
    }
    for &byte in &data[at..] {
      symbols.literal(byte);
    }
    data.len()
  }

  /// How far back there may be a match of `len` bytes for `data[at..]`, 0 for nowhere. It
  /// compares only the last eight of them, or all if there are fewer, and finds nothing where
  /// less than a word is left.
  #[inline]
  fn look(&mut self, data: &[u8], at: usize, len: usize) -> [usize; 2] {
    let position = self.start.wrapping_add(at as u32);
    let farthest = at.min(WINDOW);
    let skipped = len.saturating_sub(WORD);
    let unused = 8 * (WORD - (len - skipped));
    if at + skipped + WORD > data.len() {
      return NOWHERE;
    }
    // SAFETY: checked above.
    let word = unsafe { word(data, at + skipped) };
    self.note(data, at).map(|seen| {
      let distance = position.wrapping_sub(seen) as usize;
      // Any entry will do: it counts only if it leads to the same bytes within this body.
      let within = distance.wrapping_sub(1) < farthest;
      let distance = if within { distance } else { 0 };
      // SAFETY: this is `distance` ahead of the word above, and `distance` is at most `at`.
      let there = unsafe { self::word(data, at + skipped - distance) };
      if within && (word ^ there) << unused == 0 {
        distance
      } else {
        0
      }
    })
  }

  /// Remembers the word at `at`, which must be there, and returns where the same hash was before.
  #[inline]
  fn note(&mut self, data: &[u8], at: usize) -> [u32; 2] {
    assert!(at + WORD <= data.len());
    // SAFETY: checked above.
    let start = unsafe { word(data, at) } << (8 * (WORD - MIN_MATCH));
    let hash = start.wrapping_mul(0x9E37_79B1_85EB_CA87) >> (64 - SLOT_BITS);
    let slot = &mut self.seen[hash as usize];
    let before = *slot;
    *slot = [self.start.wrapping_add(at as u32), before[0]];
    before
  }
}

const NOWHERE: [usize; 2] = [0; 2];

/// The longer one of the matches that lie as far back as `near` says.
#[inline]
fn longest(data: &[u8], at: usize, near: [usize; 2]) -> Match {
  let end = data.len().min(at + MAX_MATCH);
  let [near, far] = near.map(|distance| Match {
    len: if distance == 0 {
      0
    } else {
      common(&data[at - distance..], &data[at..end])
    },
    distance,
  });
  if far.len > near.len { far } else { near }
}

const WORD: usize = 8;

/// The eight bytes from `at` on, the first of them lowest.
///
/// # Safety
///
/// `data` has at least `at + 8` bytes.
#[inline]
unsafe fn word(data: &[u8], at: usize) -> u64 {
  debug_assert!(at + WORD <= data.len());
  // SAFETY: the caller promises that the bytes are there, and a byte array needs no alignment.
  u64::from_le_bytes(unsafe { *data.as_ptr().add(at).cast::<[u8; WORD]>() })
}

/// How many bytes `a` and `b` have in common at their start.
#[inline]
fn common(a: &[u8], b: &[u8]) -> usize {
  let (words, rest) = b.as_chunks();
  for (i, (x, y)) in a.as_chunks().0.iter().zip(words).enumerate() {
    let differ = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
    if differ != 0 {
      return 8 * i + (differ.trailing_zeros() / 8) as usize;
    }
  }
  let done = b.len() - rest.len();
  done
    + a[done..]
      .iter()
      .zip(rest)
      .take_while(|(x, y)| x == y)
      .count()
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
