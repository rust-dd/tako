use bytes::Bytes;
use http::HeaderMap;
use http::Method;

use super::Connection;
use super::Error;
use crate::fields::RequestHead;
use crate::fields::Section;
use crate::h3::Code;
use crate::h3::frame;
use crate::h3::frame::FrameReader;
use crate::h3::frame::Piece;
use crate::h3::qpack::DecodeError;

#[derive(Debug)]
pub enum Event {
  /// The request head; its body, if any, follows as `Data`.
  Head(RequestHead),
  /// Request body bytes, a slice of the input.
  Data(Bytes),
  /// Trailers, which end the body.
  Trailers(HeaderMap),
  /// The stream carries data of this WebTransport session from what is left of the input on;
  /// this side reads no more of it.
  WebTransport { session_id: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
  /// Nothing read yet.
  Start,
  Head,
  Body,
  Trailers,
  /// The stream ended or failed; anything more is dropped.
  Closed,
  /// WebTransport data, left to the driver.
  Session,
}

/// The receive side of a request stream (RFC 9114, section 4.1): HEADERS, DATA, then optional
/// trailing HEADERS, with unknown frames anywhere.
#[derive(Debug)]
pub struct RequestStream {
  frames: FrameReader,
  state: State,
  connect: bool,
  expected_len: Option<u64>,
  received: u64,
}

impl RequestStream {
  pub(super) fn new() -> Self {
    Self {
      frames: FrameReader::new(),
      state: State::Start,
      connect: false,
      expected_len: None,
      received: 0,
    }
  }

  /// Reads the next event off `input`; `None` once `input` is used up. Feed it every chunk of
  /// the stream in order, calling it until `None` each time.
  pub fn recv(&mut self, conn: &mut Connection, input: &mut Bytes) -> Result<Option<Event>, Error> {
    conn.check_open()?;
    match self.state {
      State::Closed => {
        input.clear();
        return Ok(None);
      }
      State::Session => return Ok(None),
      _ => {}
    }
    self.read(conn, input).map_err(|error| {
      self.state = State::Closed;
      input.clear();
      conn.record(error)
    })
  }

  /// The stream ended cleanly; `Ok` means the request is complete.
  pub fn finish(&mut self, conn: &mut Connection) -> Result<(), Error> {
    conn.check_open()?;
    let state = std::mem::replace(&mut self.state, State::Closed);
    let result = match state {
      State::Closed | State::Session => Ok(()),
      _ if !self.frames.is_idle() => Err(Error::Connection(Code::H3_FRAME_ERROR)),
      State::Start | State::Head => Err(Error::Stream(Code::H3_REQUEST_INCOMPLETE)),
      State::Body if !self.length_matches() => Err(Error::Stream(Code::H3_MESSAGE_ERROR)),
      State::Body | State::Trailers => Ok(()),
    };
    result.map_err(|error| conn.record(error))
  }

  fn read(&mut self, conn: &mut Connection, input: &mut Bytes) -> Result<Option<Event>, Error> {
    while let Some(piece) = self.frames.poll(input) {
      match piece {
        Piece::Head { ty, len } => {
          if let Some(event) = self.on_head(conn, ty, len)? {
            return Ok(Some(event));
          }
        }
        Piece::Data(data) => return Ok(Some(Event::Data(data))),
        Piece::Payload { payload, .. } => return self.on_headers(conn, &payload).map(Some),
      }
    }
    Ok(None)
  }

  fn on_head(&mut self, conn: &Connection, ty: u64, len: u64) -> Result<Option<Event>, Error> {
    let unexpected = Error::Connection(Code::H3_FRAME_UNEXPECTED);
    let first = self.state == State::Start;
    if first {
      self.state = State::Head;
    }
    match ty {
      frame::DATA if self.state != State::Body => return Err(unexpected),
      frame::DATA => {
        self.received = self.received.saturating_add(len);
        if self
          .expected_len
          .is_some_and(|expected| self.received > expected)
        {
          return Err(Error::Stream(Code::H3_MESSAGE_ERROR));
        }
        self.frames.stream();
      }
      frame::HEADERS => {
        let limit = conn.config.max_field_section_size.saturating_mul(2);
        match self.state {
          State::Head if len > limit => return Err(Error::HeadTooLarge),
          // Once a CONNECT is accepted, only DATA may follow (section 4.4).
          State::Body if self.connect => return Err(unexpected),
          State::Body if len > limit => return Err(Error::Stream(Code::H3_EXCESSIVE_LOAD)),
          State::Head | State::Body => self.frames.buffer(),
          _ => return Err(unexpected),
        }
      }
      frame::WEBTRANSPORT_STREAM if conn.config.webtransport_sessions.is_some() => {
        if !first {
          return Err(Error::Connection(Code::H3_FRAME_ERROR));
        }
        self.state = State::Session;
        return Ok(Some(Event::WebTransport { session_id: len }));
      }
      frame::CANCEL_PUSH
      | frame::SETTINGS
      | frame::PUSH_PROMISE
      | frame::GOAWAY
      | frame::MAX_PUSH_ID => return Err(unexpected),
      ty if frame::is_http2_only(ty) => return Err(unexpected),
      _ => {}
    }
    Ok(None)
  }

  fn on_headers(&mut self, conn: &mut Connection, block: &[u8]) -> Result<Event, Error> {
    let mut section = Section::default();
    let fits = conn
      .decoder
      .decode(block, &mut section)
      .map_err(|error| match error {
        DecodeError::IntegerOverflow => Error::Stream(Code::QPACK_DECOMPRESSION_FAILED),
        _ => Error::Connection(Code::QPACK_DECOMPRESSION_FAILED),
      })?;
    let malformed = |_| Error::Stream(Code::H3_MESSAGE_ERROR);
    if self.state == State::Body {
      if !fits {
        return Err(Error::Stream(Code::H3_EXCESSIVE_LOAD));
      }
      if !self.length_matches() {
        return Err(Error::Stream(Code::H3_MESSAGE_ERROR));
      }
      let trailers = section.into_trailers().map_err(malformed)?;
      self.state = State::Trailers;
      return Ok(Event::Trailers(trailers));
    }
    if !fits {
      return Err(Error::HeadTooLarge);
    }
    section.check_authority().map_err(malformed)?;
    let (head, expected_len) = section
      .into_request(conn.config.enable_connect_protocol)
      .map_err(malformed)?;
    self.connect = head.method == Method::CONNECT;
    self.expected_len = expected_len;
    self.state = State::Body;
    Ok(Event::Head(head))
  }

  fn length_matches(&self) -> bool {
    self
      .expected_len
      .is_none_or(|expected| expected == self.received)
  }
}
