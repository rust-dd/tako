//! W3C Trace Context: a valid inbound `traceparent` continues with a fresh span id, otherwise a
//! new trace starts; [`TraceContext`] reaches handlers and both headers are echoed back.
//!
//! ```text
//! traceparent: <version>-<trace-id>-<parent-id>-<flags>
//! ```

use std::fmt;
use std::future::Future;

use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

/// Header carrying the W3C trace context.
pub const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");
/// Header carrying vendor-specific trace state.
pub const TRACESTATE: HeaderName = HeaderName::from_static("tracestate");

/// An id of `N` bytes, at most 16; displayed as lowercase hex.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Id<const N: usize>(pub [u8; N]);

/// Shared by every span of a trace.
pub type TraceId = Id<16>;
/// One hop of a trace.
pub type SpanId = Id<8>;

impl<const N: usize> Id<N> {
  /// `None` for anything but `2 * N` hex digits that are not all zero.
  fn parse(hex: &[u8]) -> Option<Self> {
    let mut id = [0; N];
    if hex.len() != 2 * N {
      return None;
    }
    for (byte, pair) in id.iter_mut().zip(hex.as_chunks::<2>().0) {
      *byte = parse_byte(*pair)?;
    }
    (id != [0; N]).then_some(Self(id))
  }

  fn write_hex(&self, out: &mut [u8]) {
    for (pair, byte) in out.as_chunks_mut::<2>().0.iter_mut().zip(self.0) {
      *pair = hex_byte(byte);
    }
  }
}

impl<const N: usize> fmt::Display for Id<N> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    const { assert!(N <= 16) };
    let mut hex = [0; 32];
    self.write_hex(&mut hex);
    f.pad(std::str::from_utf8(&hex[..2 * N]).expect("hex digits are ASCII"))
  }
}

impl<const N: usize> fmt::Debug for Id<N> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, f)
  }
}

fn hex_byte(byte: u8) -> [u8; 2] {
  const DIGITS: &[u8; 16] = b"0123456789abcdef";
  [byte >> 4, byte & 15].map(|digit| DIGITS[usize::from(digit)])
}

fn parse_byte(pair: [u8; 2]) -> Option<u8> {
  let [high, low] = pair.map(|digit| char::from(digit).to_digit(16));
  Some((high? << 4 | low?) as u8)
}

/// `parent_id` is set only when a valid `traceparent` arrived.
#[derive(Debug, Clone)]
pub struct TraceContext {
  pub trace_id: TraceId,
  /// Fresh for this hop.
  pub span_id: SpanId,
  pub parent_id: Option<SpanId>,
  /// `sampled` is 1 and `random` is 2. Inbound bits without a meaning are cleared.
  pub flags: u8,
  /// The inbound `tracestate`, unless its `traceparent` was missing or not valid.
  pub tracestate: Option<HeaderValue>,
}

impl TraceContext {
  /// The next hop of the trace in `headers`, or a new trace if there is no valid one.
  pub fn from_headers(headers: &HeaderMap) -> Self {
    let random = uuid::Uuid::new_v4().into_bytes();
    let inbound = headers.get(TRACEPARENT).and_then(parse_traceparent);
    let tracestate = inbound.and_then(|_| tracestate(headers));
    let (trace_id, parent_id, flags) = match inbound {
      Some((trace, parent, flags)) => (trace, Some(parent), flags),
      None => (Id(random), None, 0),
    };
    Self {
      trace_id,
      // A new trace's first span may share the trace's bytes, as with B3.
      span_id: half(random),
      parent_id,
      flags,
      tracestate,
    }
  }

  /// `traceparent` and `tracestate` for an outbound request or a
  /// [`Queue`](tako_rs_core::queue::Queue) job.
  pub fn headers(&self) -> HeaderMap {
    let mut headers = HeaderMap::with_capacity(2);
    headers.insert(TRACEPARENT, self.to_header());
    if let Some(state) = &self.tracestate {
      headers.insert(TRACESTATE, state.clone());
    }
    headers
  }

  /// Renders the W3C `traceparent` wire format.
  pub fn to_header(&self) -> HeaderValue {
    let mut header = *b"00-00000000000000000000000000000000-0000000000000000-00";
    self.trace_id.write_hex(&mut header[3..35]);
    self.span_id.write_hex(&mut header[36..52]);
    header[53..].copy_from_slice(&hex_byte(self.flags));
    HeaderValue::from_bytes(&header).expect("hex digits and dashes are valid")
  }
}

pub struct Traceparent {
  emit_tracestate: bool,
}

impl Default for Traceparent {
  fn default() -> Self {
    Self::new()
  }
}

impl Traceparent {
  pub fn new() -> Self {
    Self {
      emit_tracestate: true,
    }
  }

  /// Disables echoing `tracestate` in responses (it is still readable from
  /// [`TraceContext::tracestate`] in handlers).
  pub fn skip_tracestate(mut self) -> Self {
    self.emit_tracestate = false;
    self
  }
}

/// `<2 hex>-<32 hex>-<16 hex>-<2 hex>`, which a version after 00 may continue with `-`.
fn parse_traceparent(value: &HeaderValue) -> Option<(TraceId, SpanId, u8)> {
  let (known, more) = value.as_bytes().split_first_chunk::<55>()?;
  let version = parse_byte([known[0], known[1]])?;
  let ended = more.is_empty() || (version > 0 && more[0] == b'-');
  if version == 0xff || !ended || [known[2], known[35], known[52]] != *b"---" {
    return None;
  }
  Some((
    Id::parse(&known[3..35])?,
    Id::parse(&known[36..52])?,
    parse_byte([known[53], known[54]])? & 3,
  ))
}

/// All `tracestate` fields as one, if they are visible ASCII.
fn tracestate(headers: &HeaderMap) -> Option<HeaderValue> {
  let mut fields = headers.get_all(TRACESTATE).iter();
  let first = fields.next()?;
  let state = match fields.next() {
    None => first.clone(),
    Some(second) => {
      let all = [first, second].into_iter().chain(fields);
      let all = all.map(HeaderValue::as_bytes).collect::<Vec<_>>();
      HeaderValue::from_bytes(&all.join(&b',')).ok()?
    }
  };
  state.to_str().is_ok().then_some(state)
}

/// The first eight of 16 bytes from the system.
fn half(bytes: [u8; 16]) -> SpanId {
  let mut span = [0; 8];
  span.copy_from_slice(&bytes[..8]);
  Id(span)
}

impl<M: Mode> Hook<M> for Traceparent {
  /// `traceparent` and `tracestate` for the response.
  type Carry = (HeaderValue, Option<HeaderValue>);

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<Self::Carry, Response> {
    let context = TraceContext::from_headers(req.headers());
    let echo = context.tracestate.clone().filter(|_| self.emit_tracestate);
    let header = context.to_header();
    req.extensions_mut().insert(context);
    Ok((header, echo))
  }

  fn after(&self, (parent, state): Self::Carry, mut response: Response) -> After<M> {
    let headers = response.headers_mut();
    headers.insert(TRACEPARENT, parent);
    if let Some(state) = state {
      headers.insert(TRACESTATE, state);
    }
    After::Ready(response)
  }
}

install_hook!(Traceparent);
