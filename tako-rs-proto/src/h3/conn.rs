//! The server side of an HTTP/3 connection: the QUIC library owns the streams, the driver hands
//! each stream's bytes to its state here and writes what this side encodes.

use bytes::BufMut;
use bytes::BytesMut;

use super::Code;
use super::Settings;
use super::frame;
use super::qpack;
use super::qpack::Decoder;
use super::settings;
use super::varint;

mod request;
mod uni;

pub use request::Event;
pub use request::RequestStream;
pub use uni::UniEvent;
pub use uni::UniKind;
pub use uni::UniStream;

/// Above the ID of every request stream: a GOAWAY with it refuses none.
const NO_LIMIT: u64 = (1 << 62) - 4;

/// What this side advertises in its SETTINGS and enforces.
#[derive(Debug, Clone, Copy)]
pub struct Config {
  /// `SETTINGS_MAX_FIELD_SECTION_SIZE`; a larger request head is answered with 431.
  pub max_field_section_size: u64,
  /// `SETTINGS_ENABLE_CONNECT_PROTOCOL`: accept extended CONNECT (RFC 9220).
  pub enable_connect_protocol: bool,
  /// `SETTINGS_H3_DATAGRAM` (RFC 9297).
  pub enable_datagram: bool,
  /// Advertise WebTransport with this many sessions; its streams are then reported to the
  /// driver, not parsed.
  pub webtransport_sessions: Option<u64>,
  /// Add a reserved setting, as RFC 9114, section 7.2.4.1 recommends.
  pub grease: bool,
}

impl Default for Config {
  fn default() -> Self {
    Self {
      max_field_section_size: 16 << 10,
      enable_connect_protocol: false,
      enable_datagram: false,
      webtransport_sessions: None,
      grease: true,
    }
  }
}

/// How a stream's bytes failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
  /// Close the connection with this code.
  Connection(Code),
  /// Reset the stream and stop reading it with this code; the connection carries on.
  Stream(Code),
  /// The request head is over our field section limit: answer 431, then stop reading the
  /// stream with `H3_NO_ERROR`.
  HeadTooLarge,
}

#[derive(Debug)]
pub struct Connection {
  config: Config,
  decoder: Decoder,
  peer: Option<Settings>,
  /// Whether the peer opened its control, QPACK encoder and QPACK decoder streams.
  critical: [bool; 3],
  max_push_id: Option<u64>,
  peer_goaway: Option<u64>,
  /// The stream ID our GOAWAY carried; requests from it on are rejected.
  goaway: Option<u64>,
  /// The stream ID after the highest request accepted.
  next_request: u64,
  closed: Option<Code>,
}

impl Connection {
  #[must_use]
  pub fn new(config: Config) -> Self {
    Self {
      config,
      decoder: Decoder::new(config.max_field_section_size),
      peer: None,
      critical: [false; 3],
      max_push_id: None,
      peer_goaway: None,
      goaway: None,
      next_request: 0,
      closed: None,
    }
  }

  #[must_use]
  pub fn config(&self) -> &Config {
    &self.config
  }

  /// The bytes that start our control stream, its type and our SETTINGS; they go on a new
  /// unidirectional stream as soon as the connection can send.
  pub fn open_control(&self, out: &mut BytesMut) {
    varint::encode(uni::CONTROL, out);
    settings::encode(&self.config, out);
  }

  /// Takes a new client-initiated bidirectional stream; `H3_REQUEST_REJECTED` for one at or
  /// past our GOAWAY, with which the driver resets it and stops reading it.
  pub fn accept_request(&mut self, stream_id: u64) -> Result<RequestStream, Code> {
    if self.goaway.is_some_and(|limit| stream_id >= limit) {
      return Err(Code::H3_REQUEST_REJECTED);
    }
    self.next_request = self.next_request.max(stream_id + 4);
    Ok(RequestStream::new())
  }

  /// Appends the GOAWAY frame that starts a shutdown to our control stream: it asks the client
  /// for no new requests, and refuses none that are on their way (RFC 9114, section 5.2).
  pub fn announce_goaway(&mut self, out: &mut BytesMut) {
    if self.goaway.is_none() {
      self.goaway = Some(NO_LIMIT);
      frame::goaway(NO_LIMIT, out);
    }
  }

  /// Appends the GOAWAY frame that ends it: accepted requests finish, later ones are rejected.
  pub fn goaway(&mut self, out: &mut BytesMut) {
    if self.goaway.is_none_or(|limit| limit > self.next_request) {
      self.goaway = Some(self.next_request);
      frame::goaway(self.next_request, out);
    }
  }

  /// This side announced that it goes away.
  #[must_use]
  pub fn is_going_away(&self) -> bool {
    self.goaway.is_some()
  }

  /// The peer's SETTINGS, once its control stream delivered them.
  #[must_use]
  pub fn peer_settings(&self) -> Option<&Settings> {
    self.peer.as_ref()
  }

  /// The push ID of the peer's last GOAWAY: it is shutting the connection down.
  #[must_use]
  pub fn peer_goaway(&self) -> Option<u64> {
    self.peer_goaway
  }

  /// Once the connection failed, every stream reports that error.
  fn check_open(&self) -> Result<(), Error> {
    self
      .closed
      .map_or(Ok(()), |code| Err(Error::Connection(code)))
  }

  fn record(&mut self, error: Error) -> Error {
    if let Error::Connection(code) = error {
      self.closed.get_or_insert(code);
    }
    error
  }
}

/// Appends a HEADERS frame with a response head: `:status`, then `lines`, which
/// [`qpack::encode_fields`] made, then `fields` as (name, value, sensitive), names lowercase.
pub fn encode_head<'a>(
  status: u16,
  lines: &[u8],
  fields: impl IntoIterator<Item = (&'a [u8], &'a [u8], bool)>,
  out: &mut BytesMut,
) {
  frame::headers(out, |out| {
    qpack::encode(Some(status), [], out);
    out.extend_from_slice(lines);
    qpack::encode_fields(fields, out);
  });
}

/// Appends a HEADERS frame with trailers, which end the response.
pub fn encode_trailers<'a>(
  fields: impl IntoIterator<Item = (&'a [u8], &'a [u8], bool)>,
  out: &mut BytesMut,
) {
  frame::headers(out, |out| qpack::encode(None, fields, out));
}

/// Appends the start of a WebTransport stream this side opens: the uni stream type 0x54 or the
/// bidi signal 0x41, then the session ID (draft-ietf-webtrans-http3).
pub fn encode_webtransport_stream(bidirectional: bool, session_id: u64, out: &mut impl BufMut) {
  let ty = if bidirectional {
    frame::WEBTRANSPORT_STREAM
  } else {
    uni::WEBTRANSPORT
  };
  varint::encode(ty, out);
  varint::encode(session_id, out);
}
