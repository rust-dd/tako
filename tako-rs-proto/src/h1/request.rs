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
  fields: Vec<(Span, Span)>,
  pub version: Version,
  pub framing: Framing,
  pub keep_alive: bool,
  pub expect_continue: bool,
  /// `Connection: upgrade` with an `Upgrade` field.
  pub upgrade: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
  start: usize,
  end: usize,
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
      Ok(httparse::Status::Complete(len)) if len > limits.max_head_len => {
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
    let base = buf.as_ptr() as usize;
    let span = |part: &[u8]| {
      let start = part.as_ptr() as usize - base;
      Span {
        start,
        end: start + part.len(),
      }
    };
    let method = span(request.method.unwrap_or_default().as_bytes());
    let target = span(request.path.unwrap_or_default().as_bytes());
    let fields = request
      .headers
      .iter()
      .map(|header| (span(header.name.as_bytes()), span(header.value)))
      .collect::<Vec<_>>();
    // Splitting keeps the bytes where they are, so the spans stay valid.
    let bytes = buf.split_to(len).freeze();
    let semantics = Semantics::of(
      fields
        .iter()
        .map(|&(name, value)| (&bytes[name.start..name.end], &bytes[value.start..value.end])),
      version,
    )?;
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
    &self.bytes[self.method.start..self.method.end]
  }

  /// The request target as sent: origin, absolute, authority or asterisk form.
  #[must_use]
  pub fn target(&self) -> Bytes {
    self.bytes.slice(self.target.start..self.target.end)
  }

  /// Field names keep the case the client used; values share the head's memory.
  pub fn fields(&self) -> impl ExactSizeIterator<Item = (&[u8], Bytes)> + '_ {
    self.fields.iter().map(|&(name, value)| {
      (
        &self.bytes[name.start..name.end],
        self.bytes.slice(value.start..value.end),
      )
    })
  }
}

struct Semantics {
  framing: Framing,
  keep_alive: bool,
  expect_continue: bool,
  upgrade: bool,
}

impl Semantics {
  fn of<'a>(
    fields: impl Iterator<Item = (&'a [u8], &'a [u8])>,
    version: Version,
  ) -> Result<Self, Error> {
    let mut length = None;
    let mut chunked = false;
    let mut hosts = 0;
    let mut close = false;
    let mut keep_alive = false;
    let mut connection_upgrade = false;
    let mut upgrade_field = false;
    let mut expect_continue = false;
    for (name, value) in fields {
      if name.eq_ignore_ascii_case(b"content-length") {
        for part in tokens(value) {
          let parsed = parse_length(part)?;
          if length.replace(parsed).is_some_and(|seen| seen != parsed) {
            return Err(Error::Malformed);
          }
        }
      } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
        if version == Version::Http10 || chunked {
          return Err(Error::Malformed);
        }
        let mut codings = tokens(value).peekable();
        while let Some(coding) = codings.next() {
          match (
            coding.eq_ignore_ascii_case(b"chunked"),
            codings.peek().is_none(),
          ) {
            (true, true) => chunked = true,
            // RFC 9112, section 6.3: chunked must be the final coding, applied once.
            (true, false) => return Err(Error::Malformed),
            (false, _) => return Err(Error::UnsupportedCoding),
          }
        }
        if !chunked {
          return Err(Error::Malformed);
        }
      } else if name.eq_ignore_ascii_case(b"host") {
        hosts += 1;
      } else if name.eq_ignore_ascii_case(b"connection") {
        for option in tokens(value) {
          close |= option.eq_ignore_ascii_case(b"close");
          keep_alive |= option.eq_ignore_ascii_case(b"keep-alive");
          connection_upgrade |= option.eq_ignore_ascii_case(b"upgrade");
        }
      } else if name.eq_ignore_ascii_case(b"upgrade") {
        upgrade_field = true;
      } else if name.eq_ignore_ascii_case(b"expect") {
        expect_continue = value.trim_ascii().eq_ignore_ascii_case(b"100-continue");
      }
    }
    // A missing Host is tolerated as it was before; two of them make the authority ambiguous.
    if hosts > 1 {
      return Err(Error::Malformed);
    }
    let framing = match (chunked, length) {
      (true, Some(_)) => return Err(Error::Malformed),
      (true, None) => Framing::Chunked,
      (false, Some(0) | None) => Framing::None,
      (false, Some(len)) => Framing::Length(len),
    };
    Ok(Self {
      framing,
      keep_alive: match version {
        Version::Http11 => !close,
        Version::Http10 => keep_alive && !close,
      },
      expect_continue: expect_continue && version == Version::Http11,
      upgrade: connection_upgrade && upgrade_field,
    })
  }
}

fn tokens(value: &[u8]) -> impl Iterator<Item = &[u8]> {
  value
    .split(|&byte| byte == b',')
    .map(<[u8]>::trim_ascii)
    .filter(|part| !part.is_empty())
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
