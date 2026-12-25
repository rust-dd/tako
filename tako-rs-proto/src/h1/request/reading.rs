use super::Error;
use super::Framing;
use super::Version;

/// What the fields say about framing and the connection, read one field at a time.
#[derive(Default)]
pub(super) struct Reading {
  length: Option<u64>,
  chunked: bool,
  hosts: u32,
  connection: Options,
  upgrade_field: bool,
  expect_continue: bool,
}

/// The `Connection` options that matter here.
#[derive(Default)]
struct Options {
  close: bool,
  keep_alive: bool,
  upgrade: bool,
}

pub(super) struct Semantics {
  pub(super) framing: Framing,
  pub(super) keep_alive: bool,
  pub(super) expect_continue: bool,
  pub(super) upgrade: bool,
}

impl Reading {
  /// Takes one field as scanned, so its value has no whitespace around it.
  pub(super) fn read(&mut self, name: &[u8], value: &[u8], version: Version) -> Result<(), Error> {
    // The length picks the one name a field can be, so most fields cost one comparison.
    match name.len() {
      14 if name.eq_ignore_ascii_case(b"content-length") => {
        // Not a list rule: an empty value or element is invalid, not skipped.
        for part in value.split(|&byte| byte == b',').map(<[u8]>::trim_ascii) {
          let parsed = parse_length(part)?;
          if self
            .length
            .replace(parsed)
            .is_some_and(|seen| seen != parsed)
          {
            return Err(Error::Malformed);
          }
        }
      }
      17 if name.eq_ignore_ascii_case(b"transfer-encoding") => {
        if version == Version::Http10 || self.chunked {
          return Err(Error::Malformed);
        }
        let mut codings = tokens(value).peekable();
        while let Some(coding) = codings.next() {
          match (
            coding.eq_ignore_ascii_case(b"chunked"),
            codings.peek().is_none(),
          ) {
            (true, true) => self.chunked = true,
            // RFC 9112, section 6.3: chunked must be the final coding, applied once.
            (true, false) => return Err(Error::Malformed),
            (false, _) => return Err(Error::UnsupportedCoding),
          }
        }
        if !self.chunked {
          return Err(Error::Malformed);
        }
      }
      4 if name.eq_ignore_ascii_case(b"host") => {
        self.hosts += 1;
        if !value.iter().all(|&byte| AUTHORITY[usize::from(byte)]) {
          return Err(Error::Malformed);
        }
      }
      10 if name.eq_ignore_ascii_case(b"connection") => {
        for option in tokens(value) {
          let options = &mut self.connection;
          options.close |= option.eq_ignore_ascii_case(b"close");
          options.keep_alive |= option.eq_ignore_ascii_case(b"keep-alive");
          options.upgrade |= option.eq_ignore_ascii_case(b"upgrade");
        }
      }
      7 if name.eq_ignore_ascii_case(b"upgrade") => self.upgrade_field = true,
      6 if name.eq_ignore_ascii_case(b"expect") => {
        self.expect_continue = value.eq_ignore_ascii_case(b"100-continue");
      }
      _ => {}
    }
    Ok(())
  }

  pub(super) fn finish(self, version: Version) -> Result<Semantics, Error> {
    // RFC 9112, section 3.2: an HTTP/1.1 request carries exactly one Host field.
    if self.hosts > 1 || (self.hosts == 0 && version == Version::Http11) {
      return Err(Error::Malformed);
    }
    let framing = match (self.chunked, self.length) {
      (true, Some(_)) => return Err(Error::Malformed),
      (true, None) => Framing::Chunked,
      (false, Some(0) | None) => Framing::None,
      (false, Some(len)) => Framing::Length(len),
    };
    Ok(Semantics {
      framing,
      keep_alive: match version {
        Version::Http11 => !self.connection.close,
        Version::Http10 => self.connection.keep_alive && !self.connection.close,
      },
      expect_continue: self.expect_continue && version == Version::Http11,
      upgrade: self.connection.upgrade && self.upgrade_field,
    })
  }
}

fn tokens(value: &[u8]) -> impl Iterator<Item = &[u8]> {
  value
    .split(|&byte| byte == b',')
    .map(<[u8]>::trim_ascii)
    .filter(|part| !part.is_empty())
}

/// [`is_authority_byte`] for every byte.
static AUTHORITY: [bool; 256] = {
  let mut table = [false; 256];
  let mut byte = 0;
  loop {
    table[byte as usize] = is_authority_byte(byte);
    if byte == u8::MAX {
      break table;
    }
    byte += 1;
  }
};

/// A byte `uri-host [":" port]` may hold (RFC 3986, section 3.2.2): no userinfo, path or space.
const fn is_authority_byte(byte: u8) -> bool {
  byte.is_ascii_alphanumeric()
    || matches!(
      byte,
      b'-'
        | b'.'
        | b'_'
        | b'~'
        | b'%'
        | b'!'
        | b'$'
        | b'&'
        | b'\''
        | b'('
        | b')'
        | b'*'
        | b'+'
        | b','
        | b';'
        | b'='
        | b':'
        | b'['
        | b']'
    )
}

fn parse_length(value: &[u8]) -> Result<u64, Error> {
  if value.is_empty() || value.len() > 19 || !value.iter().all(u8::is_ascii_digit) {
    return Err(Error::Malformed);
  }
  Ok(
    value
      .iter()
      .fold(0, |len, &digit| len * 10 + u64::from(digit - b'0')),
  )
}
