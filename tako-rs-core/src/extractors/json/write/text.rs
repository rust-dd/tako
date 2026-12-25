//! Strings and integers, written without a per-byte loop or a `memcpy` call on short ones.

use serde_json::ser::CompactFormatter;
use serde_json::ser::Formatter;

use super::infallible;

const ONES: u64 = u64::from_ne_bytes([1; 8]);
const HIGH: u64 = u64::from_ne_bytes([0x80; 8]);

/// Whether any of the eight bytes is a control character, `"` or `\`.
#[inline]
fn needs_escape(word: u64) -> bool {
  let quote = word ^ (ONES * u64::from(b'"'));
  let backslash = word ^ (ONES * u64::from(b'\\'));
  let control = word.wrapping_sub(ONES * 0x20) & !word;
  let quote = quote.wrapping_sub(ONES) & !quote;
  let backslash = backslash.wrapping_sub(ONES) & !backslash;
  (control | quote | backslash) & HIGH != 0
}

#[inline]
pub(super) fn plain(byte: u8) -> bool {
  byte >= 0x20 && byte != b'"' && byte != b'\\'
}

#[inline]
fn word(bytes: &[u8]) -> u64 {
  u64::from_ne_bytes(bytes.try_into().unwrap_or_default())
}

#[inline]
fn half(bytes: &[u8]) -> u64 {
  u64::from(u32::from_ne_bytes(bytes.try_into().unwrap_or_default()))
}

/// Whether `bytes` holds a byte JSON escapes; overlapping words cover the tail, so short
/// strings take one or two tests and no loop.
#[inline]
fn any_escape(bytes: &[u8]) -> bool {
  let n = bytes.len();
  if n >= 8 {
    let mut at = 0;
    while at + 8 < n {
      if needs_escape(word(&bytes[at..at + 8])) {
        return true;
      }
      at += 8;
    }
    needs_escape(word(&bytes[n - 8..]))
  } else if n >= 4 {
    needs_escape(half(&bytes[..4]) | half(&bytes[n - 4..]) << 32)
  } else if n > 0 {
    // Spaces pad the word; they need no escape.
    let padded = u64::from(bytes[0])
      | u64::from(bytes[n / 2]) << 8
      | u64::from(bytes[n - 1]) << 16
      | (ONES * u64::from(b' ')) << 24;
    needs_escape(padded)
  } else {
    false
  }
}

/// Appends `bytes`; up to 16 of them go as two overlapping fixed-size copies.
#[inline]
fn copy(out: &mut Vec<u8>, bytes: &[u8]) {
  let n = bytes.len();
  let start = out.len();
  if n > 16 {
    out.extend_from_slice(bytes);
  } else if n >= 8 {
    out.extend_from_slice(&bytes[..8]);
    out.truncate(start + n - 8);
    out.extend_from_slice(&bytes[n - 8..]);
  } else if n >= 4 {
    out.extend_from_slice(&bytes[..4]);
    out.truncate(start + n - 4);
    out.extend_from_slice(&bytes[n - 4..]);
  } else {
    for &byte in bytes {
      out.push(byte);
    }
  }
}

/// Appends `s` as a JSON string.
#[inline]
pub(super) fn string(out: &mut Vec<u8>, s: &str) {
  out.reserve(s.len() + 2);
  out.push(b'"');
  contents(out, s);
  out.push(b'"');
}

/// Appends the escaped contents of `s`, without quotes.
#[inline]
pub(super) fn contents(out: &mut Vec<u8>, s: &str) {
  let bytes = s.as_bytes();
  if any_escape(bytes) {
    escaped(out, bytes);
  } else {
    copy(out, bytes);
  }
}

/// Escapes as `serde_json` does: short forms where JSON has them, `\u00xx` for other controls.
#[cold]
fn escaped(out: &mut Vec<u8>, bytes: &[u8]) {
  const HEX: &[u8; 16] = b"0123456789abcdef";
  let mut start = 0;
  for (index, &byte) in bytes.iter().enumerate() {
    let short: &[u8] = match byte {
      b'"' => b"\\\"",
      b'\\' => b"\\\\",
      b'\n' => b"\\n",
      b'\r' => b"\\r",
      b'\t' => b"\\t",
      0x08 => b"\\b",
      0x0c => b"\\f",
      0..0x20 => b"",
      _ => continue,
    };
    out.extend_from_slice(&bytes[start..index]);
    if short.is_empty() {
      let hex = [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]];
      out.extend_from_slice(&[b'\\', b'u', b'0', b'0', hex[0], hex[1]]);
    } else {
      out.extend_from_slice(short);
    }
    start = index + 1;
  }
  out.extend_from_slice(&bytes[start..]);
}

/// Two digits for each number below 100.
const PAIRS: &[u8; 200] = b"\
  0001020304050607080910111213141516171819202122232425262728293031323334353637383940414243444546474849\
  5051525354555657585960616263646566676869707172737475767778798081828384858687888990919293949596979899";

#[inline]
fn pair(out: &mut Vec<u8>, n: u64) {
  let at = n as usize * 2;
  out.extend_from_slice(&PAIRS[at..at + 2]);
}

/// One to four digits.
#[inline]
fn short(out: &mut Vec<u8>, n: u64) {
  if n < 10 {
    out.push(b'0' + n as u8);
  } else if n < 100 {
    pair(out, n);
  } else if n < 1000 {
    out.push(b'0' + (n / 100) as u8);
    pair(out, n % 100);
  } else {
    pair(out, n / 100);
    pair(out, n % 100);
  }
}

/// Numbers below 10^8 go by digit pairs, longer ones through `serde_json`'s formatter.
#[inline]
pub(super) fn unsigned(out: &mut Vec<u8>, n: u64) {
  if n < 10_000 {
    short(out, n);
  } else if n < 100_000_000 {
    let low = n % 10_000;
    short(out, n / 10_000);
    pair(out, low / 100);
    pair(out, low % 100);
  } else {
    infallible(CompactFormatter.write_u64(out, n));
  }
}
