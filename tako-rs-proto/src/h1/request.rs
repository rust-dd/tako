use std::mem::MaybeUninit;

use bytes::Bytes;
use bytes::BytesMut;

use super::Error;
use super::Framing;
use super::Limits;
use super::MAX_HEADERS;
use super::Version;

/// One parsed request head: the bytes as received, and where each part sits in them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead {
  bytes: Bytes,
  method: Span,
  target: Span,
  fields: Fields,
  pub version: Version,
  pub framing: Framing,
  pub keep_alive: bool,
  pub expect_continue: bool,
  /// `Connection: upgrade` with an `Upgrade` field.
  pub upgrade: bool,
}

/// A part of the head; heads are bounded far below 4 GiB, so `u32` offsets are enough.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Span {
  start: u32,
  end: u32,
}

impl Span {
  fn range(self) -> std::ops::Range<usize> {
    self.start as usize..self.end as usize
  }
}

/// Field positions inside the head itself up to [`INLINE`], so a typical request allocates
/// none; more spill to the heap.
const INLINE: usize = 16;

#[allow(
  clippy::large_enum_variant,
  reason = "keeping the spans inline is what saves the allocation"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fields {
  Inline(usize, [(Span, Span); INLINE]),
  Heap(Vec<(Span, Span)>),
}

impl Fields {
  fn with_capacity(len: usize) -> Self {
    if len > INLINE {
      return Self::Heap(Vec::with_capacity(len));
    }
    Self::Inline(0, [(Span::default(), Span::default()); INLINE])
  }

  fn push(&mut self, field: (Span, Span)) {
    match self {
      // `with_capacity` sized the variant, so an inline array has room.
      Self::Inline(len, items) => {
        items[*len] = field;
        *len += 1;
      }
      Self::Heap(items) => items.push(field),
    }
  }

  fn as_slice(&self) -> &[(Span, Span)] {
    match self {
      Self::Inline(len, items) => &items[..*len],
      Self::Heap(items) => items,
    }
  }
}

impl RequestHead {
  /// Splits one request head off the front of `buf`; `Ok(None)` means more bytes are needed.
  ///
  /// # Errors
  ///
  /// A head that is malformed, too large, or asks for something section 6 forbids, such as
  /// both `Content-Length` and `Transfer-Encoding`.
  pub fn parse(buf: &mut BytesMut, limits: &Limits) -> Result<Option<Self>, Error> {
    let mut headers = [const { MaybeUninit::<httparse::Header<'_>>::uninit() }; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut []);
    let parsed =
      request.parse_with_uninit_headers(buf, &mut headers[..limits.max_headers.min(MAX_HEADERS)]);
    let len = match parsed {
      Ok(httparse::Status::Complete(len))
        if len > limits.max_head_len || u32::try_from(len).is_err() =>
      {
        return Err(Error::TooLarge);
      }
      Ok(httparse::Status::Complete(len)) => len,
      Ok(httparse::Status::Partial) if buf.len() > limits.max_head_len => {
        return Err(Error::TooLarge);
      }
      Ok(httparse::Status::Partial) => return Ok(None),
      Err(httparse::Error::TooManyHeaders) => return Err(Error::TooLarge),
      Err(httparse::Error::Version) => return Err(Error::Version),
      Err(_) => return Err(Error::Malformed),
    };
    let version = match request.version {
      Some(0) => Version::Http10,
      Some(1) => Version::Http11,
      _ => return Err(Error::Version),
    };
    // RFC 9112, section 3.2: the target is ASCII; httparse lets bytes above 0x7F through.
    if !request.path.unwrap_or_default().is_ascii() {
      return Err(Error::Malformed);
    }
    let base = buf.as_ptr() as usize;
    // The head is under 4 GiB, checked above, so the offsets fit.
    let span = |part: &[u8]| {
      let start = part.as_ptr() as usize - base;
      Span {
        start: start as u32,
        end: (start + part.len()) as u32,
      }
    };
    let method = span(request.method.unwrap_or_default().as_bytes());
    let target = span(request.path.unwrap_or_default().as_bytes());
    let mut reading = Reading::default();
    let mut fields = Fields::with_capacity(request.headers.len());
    for header in &*request.headers {
      reading.read(header.name.as_bytes(), header.value, version)?;
      fields.push((span(header.name.as_bytes()), span(header.value)));
    }
    let semantics = reading.finish(version)?;
    // Splitting keeps the bytes where they are, so the spans stay valid.
    let bytes = buf.split_to(len).freeze();
    Ok(Some(Self {
      bytes,
      method,
      target,
      fields,
      version,
      framing: semantics.framing,
      keep_alive: semantics.keep_alive,
      expect_continue: semantics.expect_continue,
      upgrade: semantics.upgrade,
    }))
  }

  #[must_use]
  pub fn method(&self) -> &[u8] {
    &self.bytes[self.method.range()]
  }

  /// The request target as sent: origin, absolute, authority or asterisk form.
  #[must_use]
  pub fn target(&self) -> Bytes {
    self.bytes.slice(self.target.range())
  }

  /// Field names keep the case the client used; values share the head's memory.
  pub fn fields(&self) -> impl ExactSizeIterator<Item = (&[u8], Bytes)> + '_ {
    self
      .fields
      .as_slice()
      .iter()
      .map(|&(name, value)| (&self.bytes[name.range()], self.bytes.slice(value.range())))
  }
}

/// What the fields say about framing and the connection, read one field at a time.
#[derive(Default)]
struct Reading {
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

struct Semantics {
  framing: Framing,
  keep_alive: bool,
  expect_continue: bool,
  upgrade: bool,
}

impl Reading {
  fn read(&mut self, name: &[u8], value: &[u8], version: Version) -> Result<(), Error> {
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
        if !value
          .trim_ascii()
          .iter()
          .all(|&byte| AUTHORITY[usize::from(byte)])
        {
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
        self.expect_continue = value.trim_ascii().eq_ignore_ascii_case(b"100-continue");
      }
      _ => {}
    }
    Ok(())
  }

  fn finish(self, version: Version) -> Result<Semantics, Error> {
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
