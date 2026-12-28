//! The request line and field lines, accepted and refused byte for byte as httparse does with its
//! default configuration, but without a UTF-8 pass over an ASCII target.

use std::mem::MaybeUninit;

use super::Error;
use super::Field;
use super::Span;
use super::Version;
use super::reading::Reading;
use super::simd;
use crate::names;
use crate::names::FOLD;

/// Why a scan ended before a whole head.
pub(super) enum Stop {
  Partial,
  Invalid(Error),
}

const MALFORMED: Stop = Stop::Invalid(Error::Malformed);

/// A whole head's length and request line.
pub(super) struct Line {
  pub(super) len: usize,
  pub(super) fields: usize,
  pub(super) method: Span,
  pub(super) target: Span,
  pub(super) version: Version,
  /// An error the head's content gives, which counts only once the head is complete and in bounds.
  pub(super) deferred: Option<Error>,
}

/// Scans the head at the start of `buf`, writing its fields to the front of `list` and reading
/// those the engine acts on.
pub(super) fn head(
  buf: &[u8],
  list: &mut [MaybeUninit<Field>],
  reading: &mut Reading,
) -> Result<Line, Stop> {
  let start = skip_empty_lines(buf)?;
  let (method, at) = method(buf, start)?;
  let (target, ascii, at) = target(buf, at)?;
  let (version, at) = version(buf, at)?;
  let mut at = line_end(buf, at)?;
  // RFC 9112, section 3.2: the target is ASCII.
  let mut deferred = (!ascii).then_some(Error::Malformed);
  let mut fields = 0;
  loop {
    let first = byte(buf, at)?;
    if first == b'\r' || first == b'\n' {
      return Ok(Line {
        len: line_end(buf, at)?,
        fields,
        method,
        target,
        version,
        deferred,
      });
    }
    let (field, next) = field(buf, at, first)?;
    let Some(slot) = list.get_mut(fields) else {
      return Err(Stop::Invalid(Error::TooLarge));
    };
    if field.id < names::READ && deferred.is_none() {
      deferred = reading
        .read(field.id, &buf[field.value.range()], version)
        .err();
    }
    slot.write(field);
    fields += 1;
    at = next;
  }
}

fn byte(buf: &[u8], at: usize) -> Result<u8, Stop> {
  buf.get(at).copied().ok_or(Stop::Partial)
}

fn span(start: usize, end: usize) -> Span {
  // A head past 4 GiB is refused before its spans are used.
  Span {
    start: start as u32,
    end: end as u32,
  }
}

/// RFC 9112, section 2.2: empty lines before the request line are skipped.
fn skip_empty_lines(buf: &[u8]) -> Result<usize, Stop> {
  let mut at = 0;
  loop {
    match byte(buf, at)? {
      b'\r' | b'\n' => at = line_end(buf, at)?,
      _ => return Ok(at),
    }
  }
}

/// A CRLF or a bare LF at `at`, and where the next line starts.
fn line_end(buf: &[u8], at: usize) -> Result<usize, Stop> {
  match byte(buf, at)? {
    b'\n' => Ok(at + 1),
    b'\r' if byte(buf, at + 1)? == b'\n' => Ok(at + 2),
    _ => Err(MALFORMED),
  }
}

fn method(buf: &[u8], at: usize) -> Result<(Span, usize), Stop> {
  let rest = &buf[at..];
  if rest.starts_with(b"GET ") {
    return Ok((span(at, at + 3), at + 4));
  }
  if rest.starts_with(b"POST ") {
    return Ok((span(at, at + 4), at + 5));
  }
  let mut end = at;
  loop {
    match byte(buf, end)? {
      b' ' if end > at => return Ok((span(at, end), end + 1)),
      byte if TOKEN[usize::from(byte)] => end += 1,
      _ => return Err(MALFORMED),
    }
  }
}

/// The target up to its space, and whether it is ASCII; httparse admits bytes above 0x7F there.
fn target(buf: &[u8], at: usize) -> Result<(Span, bool, usize), Stop> {
  let mut end = at;
  let mut high = false;
  loop {
    end = loop {
      let Some(word) = word(buf, end) else {
        let rest = buf[end..].iter().position(|byte| !VISIBLE.contains(byte));
        break end + rest.ok_or(Stop::Partial)?;
      };
      let flags = below(word, 0x21) | above(word, 0x7E);
      if flags != 0 {
        break end + lowest(flags);
      }
      end += 8;
    };
    match buf[end] {
      b' ' => break,
      0x80.. => {
        high = true;
        end += 1;
      }
      _ => return Err(MALFORMED),
    }
  }
  let target = &buf[at..end];
  if target.is_empty() || (high && std::str::from_utf8(target).is_err()) {
    return Err(MALFORMED);
  }
  Ok((span(at, end), !high, end + 1))
}

fn version(buf: &[u8], at: usize) -> Result<(Version, usize), Stop> {
  match buf.get(at..at + 8) {
    Some(b"HTTP/1.1") => Ok((Version::Http11, at + 8)),
    Some(b"HTTP/1.0") => Ok((Version::Http10, at + 8)),
    Some(_) => Err(Stop::Invalid(Error::Version)),
    None => {
      let rest = &buf[at..];
      if b"HTTP/1.".starts_with(rest) {
        Err(Stop::Partial)
      } else {
        Err(Stop::Invalid(Error::Version))
      }
    }
  }
}

/// The field line at `at`, which starts with `first`, its value without surrounding whitespace, and
/// where the next line starts.
#[inline]
fn field(buf: &[u8], at: usize, first: u8) -> Result<(Field, usize), Stop> {
  let (colon, id) = match known_name(buf, at) {
    Some(found) => found,
    None => (any_name(buf, at, first)?, names::OTHER),
  };
  let field = |start: usize, end: usize| Field {
    name: span(at, colon),
    value: span(start, end),
    id,
  };
  let mut start = colon + 1;
  loop {
    match byte(buf, start)? {
      b' ' | b'\t' => start += 1,
      b'\r' | b'\n' => return Ok((field(start, start), line_end(buf, start)?)),
      byte if VALUE[usize::from(byte)] => break,
      _ => return Err(MALFORMED),
    }
  }
  let end = value_end(buf, start + 1)?;
  let next = line_end(buf, end)?;
  // The value starts with a byte that is not whitespace, so trimming stops before it.
  let mut last = end;
  while matches!(buf[last - 1], b' ' | b'\t') {
    last -= 1;
  }
  Ok((field(start, last), next))
}

/// Where the colon after the name at `at` is, and the name's id if it is a known one.
#[inline]
fn known_name(buf: &[u8], at: usize) -> Option<(usize, u8)> {
  let mut key = [0; 4];
  let mut controls = 0;
  for (i, slot) in key.iter_mut().enumerate() {
    let start = at + 8 * i;
    let word = word(buf, start).or_else(|| last_word(buf, start))?;
    let colon = below(word ^ (ONES * u64::from(b':')), 1);
    if colon == 0 {
      controls |= names::control(word);
      *slot = word | FOLD;
      continue;
    }
    // Ones in the bytes before the colon.
    let before = ((colon & colon.wrapping_neg()) - 1) >> 7;
    controls |= names::control(word) & before;
    *slot = (word | FOLD) & before;
    let id = names::id(&key);
    return (controls == 0 && id != names::OTHER).then(|| (start + lowest(colon), id));
  }
  None
}

/// The under 8 bytes from `at` on, with zeros after them.
#[cold]
fn last_word(buf: &[u8], at: usize) -> Option<u64> {
  let rest = buf.get(at..)?;
  let mut bytes = [0; 8];
  bytes.get_mut(..rest.len())?.copy_from_slice(rest);
  Some(u64::from_le_bytes(bytes))
}

/// Where the colon after the name at `at` is, whatever tchar bytes the name holds.
#[inline(never)]
fn any_name(buf: &[u8], at: usize, first: u8) -> Result<usize, Stop> {
  if !TOKEN[usize::from(first)] {
    return Err(MALFORMED);
  }
  // A name holding a byte other than tchar is refused wherever its colon is, or if it has none yet.
  let Some(colon) = colon(buf, at + 1) else {
    return Err(if tokens(&buf[at..]) {
      Stop::Partial
    } else {
      MALFORMED
    });
  };
  if tokens(&buf[at..colon]) {
    Ok(colon)
  } else {
    Err(MALFORMED)
  }
}

fn colon(buf: &[u8], mut at: usize) -> Option<usize> {
  loop {
    let Some(word) = word(buf, at) else {
      return buf[at..]
        .iter()
        .position(|&byte| byte == b':')
        .map(|i| at + i);
    };
    let flags = below(word ^ (ONES * u64::from(b':')), 1);
    if flags != 0 {
      return Some(at + lowest(flags));
    }
    at += 8;
  }
}

fn tokens(name: &[u8]) -> bool {
  name
    .iter()
    .fold(true, |all, &byte| all & TOKEN[usize::from(byte)])
}

/// The first byte from `at` on that a field value cannot hold: a control other than HTAB, or DEL.
#[inline]
fn value_end(buf: &[u8], mut at: usize) -> Result<usize, Stop> {
  while let Some(block) = buf.get(at..).and_then(|rest| rest.first_chunk::<16>()) {
    let refused = simd::refused(block);
    if refused != 0 {
      return Ok(at + refused.trailing_zeros() as usize / simd::BITS);
    }
    at += 16;
  }
  let rest = buf[at..].iter().position(|&byte| !VALUE[usize::from(byte)]);
  Ok(at + rest.ok_or(Stop::Partial)?)
}

fn word(buf: &[u8], at: usize) -> Option<u64> {
  let bytes = buf.get(at..)?.first_chunk::<8>()?;
  Some(u64::from_le_bytes(*bytes))
}

const ONES: u64 = u64::from_ne_bytes([0x01; 8]);
const HIGHS: u64 = u64::from_ne_bytes([0x80; 8]);

/// Flags the bytes of `word` below `n`, for `n` up to 0x80; the lowest flag is exact, as a
/// borrow only reaches a byte above a flagged one.
const fn below(word: u64, n: u8) -> u64 {
  word.wrapping_sub(ONES * n as u64) & !word & HIGHS
}

/// Flags the bytes of `word` above `n`, for `n` below 0x80; the lowest flag is exact.
const fn above(word: u64, n: u8) -> u64 {
  (word.wrapping_add(ONES * (127 - n) as u64) | word) & HIGHS
}

/// The index of the lowest flagged byte; `word` reads bytes in little-endian order.
const fn lowest(flags: u64) -> usize {
  (flags.trailing_zeros() / 8) as usize
}

const VISIBLE: std::ops::RangeInclusive<u8> = 0x21..=0x7E;

macro_rules! table {
  ($admits:expr) => {{
    let mut table = [false; 256];
    let mut byte = 0;
    while byte < 256 {
      table[byte] = $admits(byte as u8);
      byte += 1;
    }
    table
  }};
}

static TOKEN: [bool; 256] = table!(is_token);
static VALUE: [bool; 256] = table!(is_value);

/// `tchar` (RFC 9110, section 5.6.2), for method and field names.
const fn is_token(byte: u8) -> bool {
  byte.is_ascii_alphanumeric()
    || matches!(
      byte,
      b'!'
        | b'#'
        | b'$'
        | b'%'
        | b'&'
        | b'\''
        | b'*'
        | b'+'
        | b'-'
        | b'.'
        | b'^'
        | b'_'
        | b'`'
        | b'|'
        | b'~'
    )
}

/// HTAB, visible ASCII, space and obs-text: every byte but the other controls and DEL.
const fn is_value(byte: u8) -> bool {
  byte == b'\t' || (byte >= b' ' && byte != 0x7F)
}
