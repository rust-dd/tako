//! The request line and field lines, accepted and refused byte for byte as httparse does with its
//! default configuration, but without a UTF-8 pass over an ASCII target.

use super::Error;
use super::Fields;
use super::Span;
use super::Version;
use super::reading::Reading;

/// Why a scan ended before a whole head.
pub(super) enum Stop {
  Partial,
  Invalid(Error),
}

const MALFORMED: Stop = Stop::Invalid(Error::Malformed);

/// A whole head's length and request line.
pub(super) struct Line {
  pub(super) len: usize,
  pub(super) method: Span,
  pub(super) target: Span,
  pub(super) version: Version,
  /// An error the head's content gives, which counts only once the head is complete and in bounds.
  pub(super) deferred: Option<Error>,
}

/// Scans the head at the start of `buf`, recording up to `max_fields` fields and reading each.
pub(super) fn head(
  buf: &[u8],
  max_fields: usize,
  fields: &mut Fields,
  reading: &mut Reading,
) -> Result<Line, Stop> {
  let start = skip_empty_lines(buf)?;
  let (method, at) = method(buf, start)?;
  let (target, ascii, at) = target(buf, at)?;
  let (version, at) = version(buf, at)?;
  let mut at = line_end(buf, at)?;
  // RFC 9112, section 3.2: the target is ASCII.
  let mut deferred = (!ascii).then_some(Error::Malformed);
  loop {
    let first = byte(buf, at)?;
    if first == b'\r' || first == b'\n' {
      return Ok(Line {
        len: line_end(buf, at)?,
        method,
        target,
        version,
        deferred,
      });
    }
    let (name, value, next) = field(buf, at, first)?;
    if fields.len() == max_fields {
      return Err(Stop::Invalid(Error::TooLarge));
    }
    if deferred.is_none() {
      deferred = reading
        .read(&buf[name.range()], &buf[value.range()], version)
        .err();
    }
    fields.push((name, value));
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

/// The field line at `at`, which starts with `first`: its name, its value without surrounding
/// whitespace, and where the next line starts.
fn field(buf: &[u8], at: usize, first: u8) -> Result<(Span, Span, usize), Stop> {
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
  if !tokens(&buf[at..colon]) {
    return Err(MALFORMED);
  }
  let name = span(at, colon);
  let mut start = colon + 1;
  loop {
    match byte(buf, start)? {
      b' ' | b'\t' => start += 1,
      b'\r' | b'\n' => return Ok((name, span(start, start), line_end(buf, start)?)),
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
  Ok((name, span(start, last), next))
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
fn value_end(buf: &[u8], mut at: usize) -> Result<usize, Stop> {
  loop {
    let Some(word) = word(buf, at) else {
      let rest = buf[at..].iter().position(|&byte| !VALUE[usize::from(byte)]);
      return Ok(at + rest.ok_or(Stop::Partial)?);
    };
    let flags = below(word, 0x20) | below(word ^ (ONES * 0x7F), 1);
    if flags == 0 {
      at += 8;
      continue;
    }
    let stop = at + lowest(flags);
    if buf[stop] != b'\t' {
      return Ok(stop);
    }
    at = stop + 1;
  }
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
