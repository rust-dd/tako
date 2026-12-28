use bytes::Bytes;

use super::Connection;
use super::Error;
use crate::h3::Code;
use crate::h3::Settings;
use crate::h3::frame;
use crate::h3::frame::FrameReader;
use crate::h3::frame::Piece;
use crate::h3::qpack;
use crate::h3::qpack::DecoderStream;
use crate::h3::settings;
use crate::h3::varint;

pub(crate) const CONTROL: u64 = 0x00;
const PUSH: u64 = 0x01;
const QPACK_ENCODER: u64 = 0x02;
const QPACK_DECODER: u64 = 0x03;
/// draft-ietf-webtrans-http3: a session ID follows, then the session's data.
pub(crate) const WEBTRANSPORT: u64 = 0x54;

/// What a peer's unidirectional stream turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UniKind {
  Control,
  QpackEncoder,
  QpackDecoder,
  WebTransport {
    session_id: u64,
  },
  /// An unknown or reserved type (RFC 9114, section 6.2.3).
  Unknown(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UniEvent {
  /// The stream's type is known. Stop reading an `Unknown` one with `H3_STREAM_CREATION_ERROR`;
  /// the rest of a `WebTransport` one, from what is left of the input on, is the session's.
  Opened(UniKind),
  /// The peer's SETTINGS arrived; see [`Connection::peer_settings`].
  Settings,
  /// The peer started a graceful shutdown.
  GoAway { push_id: u64 },
}

#[derive(Debug)]
enum State {
  Type(varint::Partial),
  SessionId(varint::Partial),
  Control {
    frames: FrameReader,
    settings: bool,
  },
  QpackEncoder,
  QpackDecoder(DecoderStream),
  /// Data of an unknown type, dropped as it comes.
  Discard,
  /// WebTransport data, left to the driver.
  Session,
}

/// A unidirectional stream the peer opened.
#[derive(Debug)]
pub struct UniStream {
  state: State,
}

impl Default for UniStream {
  fn default() -> Self {
    Self::new()
  }
}

impl UniStream {
  #[must_use]
  pub fn new() -> Self {
    Self {
      state: State::Type(varint::Partial::default()),
    }
  }

  /// Reads the next event off `input`; `None` once `input` is used up. Feed it every chunk of
  /// the stream in order, calling it until `None` each time.
  pub fn recv(
    &mut self,
    conn: &mut Connection,
    input: &mut Bytes,
  ) -> Result<Option<UniEvent>, Error> {
    conn.check_open()?;
    self.read(conn, input).map_err(|error| {
      input.clear();
      conn.record(error)
    })
  }

  /// The stream ended, cleanly or by a reset; closing a critical stream fails the connection.
  pub fn finish(&self, conn: &mut Connection) -> Result<(), Error> {
    conn.check_open()?;
    match self.state {
      State::Control { .. } | State::QpackEncoder | State::QpackDecoder(_) => {
        Err(conn.record(Error::Connection(Code::H3_CLOSED_CRITICAL_STREAM)))
      }
      _ => Ok(()),
    }
  }

  fn read(&mut self, conn: &mut Connection, input: &mut Bytes) -> Result<Option<UniEvent>, Error> {
    loop {
      match &mut self.state {
        State::Type(partial) => {
          let Some(ty) = partial.read(input) else {
            return Ok(None);
          };
          let (state, kind) = match ty {
            CONTROL => (
              State::Control {
                frames: FrameReader::new(),
                settings: false,
              },
              UniKind::Control,
            ),
            QPACK_ENCODER => (State::QpackEncoder, UniKind::QpackEncoder),
            QPACK_DECODER => (
              State::QpackDecoder(DecoderStream::default()),
              UniKind::QpackDecoder,
            ),
            PUSH => return Err(Error::Connection(Code::H3_STREAM_CREATION_ERROR)),
            WEBTRANSPORT if conn.config.webtransport_sessions.is_some() => {
              self.state = State::SessionId(varint::Partial::default());
              continue;
            }
            _ => (State::Discard, UniKind::Unknown(ty)),
          };
          if let Some(slot) = critical(&kind) {
            if conn.critical[slot] {
              return Err(Error::Connection(Code::H3_STREAM_CREATION_ERROR));
            }
            conn.critical[slot] = true;
          }
          self.state = state;
          return Ok(Some(UniEvent::Opened(kind)));
        }
        State::SessionId(partial) => {
          let Some(session_id) = partial.read(input) else {
            return Ok(None);
          };
          self.state = State::Session;
          return Ok(Some(UniEvent::Opened(UniKind::WebTransport { session_id })));
        }
        State::Control { frames, settings } => return control(conn, frames, settings, input),
        State::QpackEncoder => {
          qpack::check_encoder_stream(input).map_err(Error::Connection)?;
          input.clear();
          return Ok(None);
        }
        State::QpackDecoder(reader) => {
          reader.read(input).map_err(Error::Connection)?;
          input.clear();
          return Ok(None);
        }
        State::Discard => {
          input.clear();
          return Ok(None);
        }
        State::Session => return Ok(None),
      }
    }
  }
}

fn critical(kind: &UniKind) -> Option<usize> {
  match kind {
    UniKind::Control => Some(0),
    UniKind::QpackEncoder => Some(1),
    UniKind::QpackDecoder => Some(2),
    _ => None,
  }
}

/// The peer's control stream (RFC 9114, section 6.2.1): SETTINGS first and only once, then
/// GOAWAY, `MAX_PUSH_ID`, `CANCEL_PUSH` and unknown frames.
fn control(
  conn: &mut Connection,
  frames: &mut FrameReader,
  settings_seen: &mut bool,
  input: &mut Bytes,
) -> Result<Option<UniEvent>, Error> {
  let unexpected = Error::Connection(Code::H3_FRAME_UNEXPECTED);
  while let Some(piece) = frames.poll(input) {
    let (ty, payload) = match piece {
      Piece::Head { ty, len } => {
        if !*settings_seen && ty != frame::SETTINGS {
          return Err(Error::Connection(Code::H3_MISSING_SETTINGS));
        }
        match ty {
          frame::SETTINGS if *settings_seen => return Err(unexpected),
          frame::SETTINGS if len > settings::MAX_PAYLOAD => {
            return Err(Error::Connection(Code::H3_EXCESSIVE_LOAD));
          }
          frame::GOAWAY | frame::MAX_PUSH_ID | frame::CANCEL_PUSH if len > 8 => {
            return Err(Error::Connection(Code::H3_FRAME_ERROR));
          }
          frame::SETTINGS | frame::GOAWAY | frame::MAX_PUSH_ID | frame::CANCEL_PUSH => {
            frames.buffer();
          }
          frame::DATA | frame::HEADERS | frame::PUSH_PROMISE => return Err(unexpected),
          ty if frame::is_http2_only(ty) => return Err(unexpected),
          _ => {}
        }
        *settings_seen = true;
        continue;
      }
      Piece::Payload { ty, payload } => (ty, payload),
      Piece::Data(_) => continue,
    };
    match ty {
      frame::SETTINGS => {
        conn.peer = Some(Settings::decode(&payload).map_err(Error::Connection)?);
        return Ok(Some(UniEvent::Settings));
      }
      frame::GOAWAY => {
        let push_id = one_varint(&payload)?;
        if conn.peer_goaway.is_some_and(|last| push_id > last) {
          return Err(Error::Connection(Code::H3_ID_ERROR));
        }
        conn.peer_goaway = Some(push_id);
        return Ok(Some(UniEvent::GoAway { push_id }));
      }
      frame::MAX_PUSH_ID => {
        let push_id = one_varint(&payload)?;
        if conn.max_push_id.is_some_and(|max| push_id < max) {
          return Err(Error::Connection(Code::H3_ID_ERROR));
        }
        conn.max_push_id = Some(push_id);
      }
      _ => {
        one_varint(&payload)?;
        // CANCEL_PUSH: we never promise a push, so no push ID is one it may name.
        return Err(Error::Connection(Code::H3_ID_ERROR));
      }
    }
  }
  Ok(None)
}

/// A payload of exactly one varint; anything else is `H3_FRAME_ERROR` (section 7.1).
fn one_varint(payload: &[u8]) -> Result<u64, Error> {
  match varint::decode(payload) {
    Some((value, len)) if len == payload.len() => Ok(value),
    _ => Err(Error::Connection(Code::H3_FRAME_ERROR)),
  }
}
