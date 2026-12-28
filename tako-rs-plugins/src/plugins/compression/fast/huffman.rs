//! Huffman codes for the symbols of a block (RFC 1951, section 3.2.2).

use super::bits::Code;

const MAX_LEN: usize = 15;
/// A count is sorted together with its symbol, which takes the low bits.
const SYMBOL_BITS: u32 = 9;
const SYMBOL: u32 = (1 << SYMBOL_BITS) - 1;

/// The best codes of at most `longest` bits for symbols that occur `counts` times.
pub(super) fn codes<const N: usize>(counts: &[u32; N], longest: usize) -> [Code; N] {
  let mut sorted = [0; N];
  let mut used = 0;
  for (symbol, &count) in counts.iter().enumerate() {
    // Always written, as a branch here would often be taken for the wrong one.
    sorted[used] = count << SYMBOL_BITS | symbol as u32;
    used += usize::from(count > 0);
  }
  // Some decoders refuse codes for fewer than two symbols.
  for (symbol, &count) in counts.iter().enumerate().take(2) {
    if used < 2 && count == 0 {
      sorted[used] = 1 << SYMBOL_BITS | symbol as u32;
      used += 1;
    }
  }
  let sorted = &mut sorted[..used];
  sorted.sort_unstable();

  let mut tree = [0; N];
  let of_len = lengths(sorted, &mut tree[..used], longest);
  let mut lens = [0; N];
  let mut rarest = sorted.iter();
  for len in (1..=longest).rev() {
    for entry in rarest.by_ref().take(of_len[len]) {
      lens[(entry & SYMBOL) as usize] = len as u8;
    }
  }
  assign(&lens)
}

/// How many symbols get a code of each length, by the method of Moffat and Katajainen: `tree`
/// holds the weights of the leaves, then those of the inner nodes, their parents and their depths.
fn lengths(sorted: &[u32], tree: &mut [u32], longest: usize) -> [usize; MAX_LEN + 1] {
  let leaves = sorted.len();
  let inner = leaves - 1;
  for (weight, entry) in tree.iter_mut().zip(sorted) {
    *weight = entry >> SYMBOL_BITS;
  }
  let (mut leaf, mut node) = (0, 0);
  for next in 0..inner {
    let mut weight = 0;
    for _ in 0..2 {
      if leaf < leaves && (node == next || tree[leaf] <= tree[node]) {
        weight += tree[leaf];
        leaf += 1;
      } else {
        weight += tree[node];
        tree[node] = next as u32;
        node += 1;
      }
    }
    tree[next] = weight;
  }
  tree[inner - 1] = 0;
  for node in (0..inner - 1).rev() {
    tree[node] = tree[tree[node] as usize] + 1;
  }

  let mut of_len = [0; MAX_LEN + 1];
  let mut inner = tree[..inner].iter().rev().peekable();
  let (mut nodes, mut depth) = (1, 0);
  while nodes > 0 {
    let mut parents = 0;
    while inner.next_if_eq(&&(depth as u32)).is_some() {
      parents += 1;
    }
    of_len[depth.min(longest)] += nodes - parents;
    nodes = 2 * parents;
    depth += 1;
  }

  // Codes cut to `longest` bits take too much room: shorter ones grow until all fit.
  let mut room = (1..=longest)
    .map(|len| of_len[len] << (longest - len))
    .sum::<usize>();
  while room > 1 << longest {
    of_len[longest] -= 1;
    let shorter = (1..longest).rev().find(|&len| of_len[len] > 0);
    if let Some(len) = shorter {
      of_len[len] -= 1;
      of_len[len + 1] += 2;
    }
    room -= 1;
  }
  of_len
}

/// The codes that a decoder makes from the length of each.
pub(super) const fn assign<const N: usize>(lens: &[u8; N]) -> [Code; N] {
  let mut next = [0u16; MAX_LEN + 2];
  let mut symbol = 0;
  while symbol < N {
    if lens[symbol] > 0 {
      next[lens[symbol] as usize + 1] += 1;
    }
    symbol += 1;
  }
  let mut len = 1;
  while len < next.len() {
    next[len] = (next[len] + next[len - 1]) << 1;
    len += 1;
  }

  let mut codes = [Code { bits: 0, len: 0 }; N];
  let mut symbol = 0;
  while symbol < N {
    let len = lens[symbol] as u16;
    if len > 0 {
      codes[symbol] = Code {
        bits: next[len as usize].reverse_bits() >> (16 - len),
        len,
      };
      next[len as usize] += 1;
    }
    symbol += 1;
  }
  codes
}
