//! The standard field names requests carry most, matched in any case without lowering them first.

use http::HeaderName;
use http::header;

/// The standard name `name` spells, in any case, if it is a common one; `name` holds only tchar
/// bytes, as the parser checked, and setting 0x20 maps no tchar but a letter onto a letter or `-`.
pub(super) fn common(name: &[u8]) -> Option<HeaderName> {
  let table: &[Entry] = match name.len() {
    4 => &LEN_4,
    6 => &LEN_6,
    7 => &LEN_7,
    10 => &LEN_10,
    12 => &LEN_12,
    13 => &LEN_13,
    14 => &LEN_14,
    15 => &LEN_15,
    17 => &LEN_17,
    21 => &LEN_21,
    25 => &LEN_25,
    _ => return None,
  };
  let key = folded(name);
  table
    .iter()
    .find(|entry| entry.key == key)
    .map(|entry| entry.name.clone())
}

static LEN_4: [Entry; 1] = [entry(b"host", header::HOST)];
static LEN_6: [Entry; 5] = [
  entry(b"accept", header::ACCEPT),
  entry(b"cookie", header::COOKIE),
  entry(b"expect", header::EXPECT),
  entry(b"origin", header::ORIGIN),
  entry(b"pragma", header::PRAGMA),
];
static LEN_7: [Entry; 2] = [
  entry(b"referer", header::REFERER),
  entry(b"upgrade", header::UPGRADE),
];
static LEN_10: [Entry; 2] = [
  entry(b"user-agent", header::USER_AGENT),
  entry(b"connection", header::CONNECTION),
];
static LEN_12: [Entry; 1] = [entry(b"content-type", header::CONTENT_TYPE)];
static LEN_13: [Entry; 3] = [
  entry(b"cache-control", header::CACHE_CONTROL),
  entry(b"authorization", header::AUTHORIZATION),
  entry(b"if-none-match", header::IF_NONE_MATCH),
];
static LEN_14: [Entry; 1] = [entry(b"content-length", header::CONTENT_LENGTH)];
static LEN_15: [Entry; 2] = [
  entry(b"accept-encoding", header::ACCEPT_ENCODING),
  entry(b"accept-language", header::ACCEPT_LANGUAGE),
];
static LEN_17: [Entry; 3] = [
  entry(b"transfer-encoding", header::TRANSFER_ENCODING),
  entry(b"if-modified-since", header::IF_MODIFIED_SINCE),
  entry(b"sec-websocket-key", header::SEC_WEBSOCKET_KEY),
];
static LEN_21: [Entry; 1] = [entry(
  b"sec-websocket-version",
  header::SEC_WEBSOCKET_VERSION,
)];
static LEN_25: [Entry; 1] = [entry(
  b"upgrade-insecure-requests",
  header::UPGRADE_INSECURE_REQUESTS,
)];

struct Entry {
  key: [u64; 4],
  name: HeaderName,
}

const fn entry(lower: &[u8], name: HeaderName) -> Entry {
  Entry {
    key: key(lower),
    name,
  }
}

/// A name of 4 to 32 bytes, case folded, as overlapping little-endian words covering every byte.
const fn key(name: &[u8]) -> [u64; 4] {
  let len = name.len();
  if len < 8 {
    return [word(name, 0, 4) | (word(name, len - 4, 4) << 32), 0, 0, 0];
  }
  let last = len - 8;
  [
    word(name, 0, 8),
    word(name, min(8, last), 8),
    word(name, min(16, last), 8),
    word(name, last, 8),
  ]
}

/// [`key`] at run time, a word per load.
fn folded(name: &[u8]) -> [u64; 4] {
  let len = name.len();
  let word = |at: usize| {
    let bytes = name.get(at..at + 8).and_then(<[u8]>::first_chunk::<8>);
    bytes.map_or(0, |bytes| u64::from_le_bytes(*bytes) | FOLD)
  };
  if len < 8 {
    let half = |at: usize| {
      let bytes = name.get(at..at + 4).and_then(<[u8]>::first_chunk::<4>);
      bytes.map_or(0, |bytes| u64::from(u32::from_le_bytes(*bytes)))
    };
    return [(half(0) | (half(len - 4) << 32)) | FOLD, 0, 0, 0];
  }
  let last = len - 8;
  [word(0), word(last.min(8)), word(last.min(16)), word(last)]
}

const FOLD: u64 = u64::from_ne_bytes([0x20; 8]);

const fn word(name: &[u8], at: usize, len: usize) -> u64 {
  let mut word = 0;
  let mut i = 0;
  while i < len {
    word |= (name[at + i] as u64 | 0x20) << (8 * i);
    i += 1;
  }
  word
}

const fn min(a: usize, b: usize) -> usize {
  if a < b { a } else { b }
}
