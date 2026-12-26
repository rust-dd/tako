//! The field names requests often carry, recognised in any case with one table lookup.

use http::HeaderName;

/// Which name a field has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Name<'a> {
  /// An index into [`KNOWN`].
  Known(usize),
  /// Any other name, as it was sent.
  Other(&'a [u8]),
}

impl<'a> Name<'a> {
  #[must_use]
  pub fn new(name: &'a [u8]) -> Self {
    Self::from_id(known(name), || name)
  }

  /// The name as `http` has it, a known one without parsing or allocating; `None` when it is
  /// not valid.
  #[inline]
  #[must_use]
  pub fn header(self) -> Option<HeaderName> {
    match self {
      Self::Known(id) => Some(HEADERS[id].clone()),
      Self::Other(name) => HeaderName::from_bytes(name).ok(),
    }
  }

  #[inline]
  pub(crate) fn from_id(id: u8, sent: impl FnOnce() -> &'a [u8]) -> Self {
    match usize::from(id) {
      id if id < COUNT => Self::Known(id),
      _ => Self::Other(sent()),
    }
  }
}

const COUNT: usize = 77;

/// Lower case and at most 32 bytes long; the HTTP/1.1 engine reads the first six itself.
pub const KNOWN: [&str; COUNT] = [
  "content-length",
  "transfer-encoding",
  "host",
  "connection",
  "upgrade",
  "expect",
  "accept",
  "accept-charset",
  "accept-encoding",
  "accept-language",
  "access-control-request-headers",
  "access-control-request-method",
  "authorization",
  "baggage",
  "cache-control",
  "cdn-loop",
  "cf-connecting-ip",
  "cf-ipcountry",
  "cf-ray",
  "cf-visitor",
  "content-encoding",
  "content-type",
  "cookie",
  "date",
  "dnt",
  "forwarded",
  "idempotency-key",
  "if-match",
  "if-modified-since",
  "if-none-match",
  "if-range",
  "if-unmodified-since",
  "origin",
  "pragma",
  "priority",
  "range",
  "referer",
  "save-data",
  "sec-ch-ua",
  "sec-ch-ua-mobile",
  "sec-ch-ua-platform",
  "sec-fetch-dest",
  "sec-fetch-mode",
  "sec-fetch-site",
  "sec-fetch-storage-access",
  "sec-fetch-user",
  "sec-gpc",
  "sec-websocket-extensions",
  "sec-websocket-key",
  "sec-websocket-protocol",
  "sec-websocket-version",
  "te",
  "traceparent",
  "tracestate",
  "trailer",
  "true-client-ip",
  "upgrade-insecure-requests",
  "user-agent",
  "via",
  "x-amz-cf-id",
  "x-amzn-trace-id",
  "x-api-key",
  "x-b3-sampled",
  "x-b3-spanid",
  "x-b3-traceid",
  "x-cloud-trace-context",
  "x-correlation-id",
  "x-csrf-token",
  "x-envoy-attempt-count",
  "x-envoy-external-address",
  "x-forwarded-for",
  "x-forwarded-host",
  "x-forwarded-port",
  "x-forwarded-proto",
  "x-real-ip",
  "x-request-id",
  "x-requested-with",
];

/// [`KNOWN`]; clones share its static memory.
static HEADERS: [HeaderName; COUNT] = {
  let mut headers = [const { HeaderName::from_static("te") }; COUNT];
  let mut id = 0;
  while id < COUNT {
    let name = HeaderName::from_static(KNOWN[id]);
    // Assigning would drop the name replaced, which a static cannot do.
    std::mem::forget(std::mem::replace(&mut headers[id], name));
    id += 1;
  }
  headers
};

pub(crate) const CONTENT_LENGTH: u8 = 0;
pub(crate) const TRANSFER_ENCODING: u8 = 1;
pub(crate) const HOST: u8 = 2;
pub(crate) const CONNECTION: u8 = 3;
pub(crate) const UPGRADE: u8 = 4;
pub(crate) const EXPECT: u8 = 5;
pub(crate) const READ: u8 = 6;
/// The id of a name that is not in [`KNOWN`].
pub(crate) const OTHER: u8 = u8::MAX;

/// A name of 1 to 32 bytes in lower case, as little-endian words with zeros after it.
pub(crate) type Key = [u64; 4];

const SLOT_BITS: u32 = 9;

static KEYS: [Key; COUNT] = LOWER;
/// The id in each slot; [`MULTIPLIER`] gives every name a slot of its own.
static SLOTS: [u8; 1 << SLOT_BITS] = {
  let mut slots = [OTHER; 1 << SLOT_BITS];
  let mut id = 0;
  while id < COUNT {
    slots[slot(&LOWER[id], MULTIPLIER)] = id as u8;
    id += 1;
  }
  slots
};

const LOWER: [Key; COUNT] = {
  let mut keys = [[0; 4]; COUNT];
  let mut id = 0;
  while id < COUNT {
    let name = KNOWN[id].as_bytes();
    let mut at = 0;
    while at < name.len() {
      keys[id][at / 8] |= (name[at] as u64) << (8 * (at % 8));
      at += 1;
    }
    id += 1;
  }
  keys
};

const MULTIPLIER: u64 = {
  let mut multiplier = 0x9E37_79B9_7F4A_7C15_u64;
  while collides(multiplier) {
    multiplier = multiplier.wrapping_mul(0xD134_2543_DE82_EF95) | 1;
  }
  multiplier
};

const fn collides(multiplier: u64) -> bool {
  let mut taken = [false; 1 << SLOT_BITS];
  let mut id = 0;
  while id < COUNT {
    let slot = slot(&LOWER[id], multiplier);
    if taken[slot] {
      return true;
    }
    taken[slot] = true;
    id += 1;
  }
  false
}

const fn slot(key: &Key, multiplier: u64) -> usize {
  let mixed = key[0] ^ key[1].rotate_left(23) ^ key[2].rotate_left(47) ^ key[3].rotate_left(11);
  (mixed.wrapping_mul(multiplier) >> (64 - SLOT_BITS)) as usize
}

/// The id of the name `key` holds, or [`OTHER`].
#[inline]
pub(crate) fn id(key: &Key) -> u8 {
  let id = SLOTS[slot(key, MULTIPLIER)];
  match KEYS.get(usize::from(id)) {
    // Four words compared by hand, as `==` on the arrays calls `memcmp`.
    Some(known) if (0..4).fold(0, |diff, i| diff | (known[i] ^ key[i])) == 0 => id,
    _ => OTHER,
  }
}

/// The id of `name`, in any case, or [`OTHER`].
fn known(name: &[u8]) -> u8 {
  if name.len() > 32 {
    return OTHER;
  }
  let (words, rest) = name.as_chunks::<8>();
  let mut key = [0; 4];
  let mut controls = 0;
  for (slot, word) in key.iter_mut().zip(words) {
    let word = u64::from_le_bytes(*word);
    controls |= control(word);
    *slot = word | FOLD;
  }
  if !rest.is_empty() {
    let word = last_word(name, rest.len());
    let mask = (1 << (8 * rest.len())) - 1;
    controls |= control(word | !mask);
    key[words.len()] = (word | FOLD) & mask;
  }
  if controls == 0 { id(&key) } else { OTHER }
}

/// The last `len` bytes of `name`, 1 to 7 of them, with zeros after them; a shorter name is `len`
/// bytes long. Loads overlap instead of reading byte by byte.
#[inline]
fn last_word(name: &[u8], len: usize) -> u64 {
  if let Some(last) = name.last_chunk::<8>() {
    return u64::from_le_bytes(*last) >> (64 - 8 * len);
  }
  if let (Some(first), Some(last)) = (name.first_chunk::<4>(), name.last_chunk::<4>()) {
    let half = |bytes: &[u8; 4]| u64::from(u32::from_le_bytes(*bytes));
    return half(first) | half(last) << (8 * (len - 4));
  }
  (name.iter().rev()).fold(0, |word, &byte| word << 8 | u64::from(byte))
}

/// Setting this maps onto a lower-case letter, a digit or `-` only itself, its upper case and a
/// control byte, so a key without controls is exact.
pub(crate) const FOLD: u64 = u64::from_ne_bytes([0x20; 8]);

/// Not zero if a byte of `word` is below 0x20.
#[inline]
pub(crate) const fn control(word: u64) -> u64 {
  const TOP: u64 = u64::from_ne_bytes([0x80; 8]);
  word.wrapping_sub(FOLD) & !word & TOP
}
