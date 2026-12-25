use bytes::Bytes;
use bytes::BytesMut;

use super::Error;
use super::Framing;
use super::Limits;
use super::MAX_HEADERS;
use super::Version;

mod reading;
mod scan;

use reading::Reading;
use scan::Stop;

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
  fn new() -> Self {
    Self::Inline(0, [(Span::default(), Span::default()); INLINE])
  }

  fn len(&self) -> usize {
    match self {
      Self::Inline(len, _) => *len,
      Self::Heap(items) => items.len(),
    }
  }

  fn push(&mut self, field: (Span, Span)) {
    match self {
      Self::Inline(len, items) if *len < INLINE => {
        items[*len] = field;
        *len += 1;
      }
      Self::Inline(_, items) => {
        let mut spilled = Vec::with_capacity(4 * INLINE);
        spilled.extend_from_slice(items);
        spilled.push(field);
        *self = Self::Heap(spilled);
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
    let mut fields = Fields::new();
    let mut reading = Reading::default();
    let max_fields = limits.max_headers.min(MAX_HEADERS);
    let line = match scan::head(buf, max_fields, &mut fields, &mut reading) {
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

  /// Field names keep the case the client used; values share the head's memory.
  pub fn fields(&self) -> impl ExactSizeIterator<Item = (&[u8], Bytes)> + '_ {
    self
      .fields
      .as_slice()
      .iter()
      .map(|&(name, value)| (&self.bytes[name.range()], self.bytes.slice(value.range())))
  }
}
