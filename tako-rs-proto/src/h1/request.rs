use std::mem::MaybeUninit;

use bytes::Bytes;
use bytes::BytesMut;

use super::Error;
use super::Framing;
use super::Limits;
use super::MAX_HEADERS;
use super::Version;
use crate::names::Name;

/// `$admits` of every byte.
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

mod reading;
mod scan;
mod simd;

use reading::Reading;
use scan::Stop;

/// One parsed request head: the bytes as received, and where each part sits in them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead<'a> {
  bytes: Bytes,
  method: Span,
  target: Span,
  fields: &'a [Field],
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

/// Where a field's name and value sit, and the id of its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Field {
  name: Span,
  value: Span,
  id: u8,
}

/// Room for the fields of one head at a time. It is too large for the state of a connection and
/// costs nothing to set up, so it belongs on the stack of whoever parses.
pub struct FieldList([MaybeUninit<Field>; MAX_HEADERS]);

impl FieldList {
  #[must_use]
  pub const fn new() -> Self {
    Self([const { MaybeUninit::uninit() }; MAX_HEADERS])
  }
}

impl Default for FieldList {
  fn default() -> Self {
    Self::new()
  }
}

impl<'a> RequestHead<'a> {
  /// Splits one request head off the front of `buf`, keeping its field positions in `list`;
  /// `Ok(None)` means more bytes are needed.
  ///
  /// # Errors
  ///
  /// A head that is malformed, too large, or asks for something section 6 forbids, such as
  /// both `Content-Length` and `Transfer-Encoding`.
  pub fn parse(
    buf: &mut BytesMut,
    limits: &Limits,
    list: &'a mut FieldList,
  ) -> Result<Option<Self>, Error> {
    let mut reading = Reading::default();
    let list = &mut list.0[..limits.max_headers.min(MAX_HEADERS)];
    let line = match scan::head(buf, list, &mut reading) {
      Ok(line) if line.len > limits.max_head_len || u32::try_from(line.len).is_err() => {
        return Err(Error::TooLarge);
      }
      Ok(line) => line,
      Err(Stop::Partial) if buf.len() > limits.max_head_len => return Err(Error::TooLarge),
      Err(Stop::Partial) => return Ok(None),
      Err(Stop::Invalid(error)) => return Err(error),
    };
    if let Some(error) = line.deferred {
      return Err(error);
    }
    let semantics = reading.finish(line.version)?;
    // Splitting keeps the bytes where they are, so the spans stay valid.
    let bytes = buf.split_to(line.len).freeze();
    // SAFETY: the scan wrote the first `line.fields` items.
    let fields = unsafe { list[..line.fields].assume_init_ref() };
    Ok(Some(Self {
      bytes,
      method: line.method,
      target: line.target,
      fields,
      version: line.version,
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

  /// A name that is not a known one keeps the case the client used; values share the head's
  /// memory.
  pub fn fields(&self) -> impl ExactSizeIterator<Item = (Name<'_>, Bytes)> + '_ {
    self.fields.iter().map(|field| {
      let name = Name::from_id(field.id, || &self.bytes[field.name.range()]);
      (name, self.bytes.slice(field.value.range()))
    })
  }
}
