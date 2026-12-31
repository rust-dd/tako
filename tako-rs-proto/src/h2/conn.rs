//! The server side of an HTTP/2 connection: socket bytes and responses in, events and socket
//! bytes out. Nothing here does I/O or knows the runtime.

use std::collections::VecDeque;

use bytes::Bytes;
use bytes::BytesMut;
use http::HeaderMap;

use super::Reason;
use super::Settings;
use super::frame;
use super::hpack::Decoder;
use super::hpack::Encoder;
use crate::fields::RequestHead;

mod output;
mod pool;
mod recv;
mod send;
mod stream;

pub use output::Output;
pub use send::StreamGone;
pub use stream::IdHasher;
use stream::RecentResets;
use stream::Recv;
pub use stream::StreamMap;
use stream::Streams;

/// Limits this side advertises and enforces.
#[derive(Debug, Clone, Copy)]
pub struct Config {
  pub max_concurrent_streams: u32,
  pub initial_window_size: u32,
  pub connection_window_size: u32,
  pub max_frame_size: u32,
  pub max_header_list_size: u32,
  pub header_table_size: u32,
  pub enable_connect_protocol: bool,
}

impl Default for Config {
  fn default() -> Self {
    Self {
      max_concurrent_streams: 100,
      initial_window_size: 1 << 20,
      connection_window_size: 1 << 20,
      max_frame_size: 16_384,
      max_header_list_size: 16 << 10,
      header_table_size: 4096,
      enable_connect_protocol: false,
    }
  }
}

#[derive(Debug)]
pub enum Event {
  Request {
    stream_id: u32,
    head: RequestHead,
    end_stream: bool,
  },
  /// Request body bytes; hand them back with [`Connection::release`] once consumed.
  Data {
    stream_id: u32,
    data: Bytes,
    end_stream: bool,
  },
  Trailers {
    stream_id: u32,
    fields: HeaderMap,
  },
  /// The stream ended early: the peer reset it, or this side did after a stream error.
  Reset {
    stream_id: u32,
    reason: Reason,
  },
  GoAway {
    last_stream_id: u32,
    reason: Reason,
  },
}

/// The connection is over; any GOAWAY owed to the peer is already in the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closed(pub Reason);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
  Preface,
  Settings,
  Open,
  Closed(Reason),
}

#[derive(Debug)]
struct Block {
  stream_id: u32,
  buf: BytesMut,
  end_stream: bool,
}

/// PING that goes with the first GOAWAY of a shutdown: its ACK says the peer read both.
const LEAVE: [u8; 8] = *b"tako-bye";
/// The highest stream ID there is, which a first GOAWAY names so that it refuses nothing.
const MAX_ID: u32 = (1 << 31) - 1;

/// How far a graceful shutdown got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leaving {
  No,
  /// The peer was told; streams it opened before it heard are still served.
  Told,
  /// It answered. Clients send that ahead of requests they already had, often in one write, so
  /// the input at hand still counts.
  Heard,
  /// Streams above this ID are ignored.
  Past(u32),
}

/// Abuse counters behind `ENHANCE_YOUR_CALM`.
#[derive(Debug, Default)]
struct Calm {
  resets: u32,
  empty_data: u32,
  control: u32,
}

#[derive(Debug)]
pub struct Connection {
  config: Config,
  phase: Phase,
  input: BytesMut,
  output: Output,
  remote: Settings,
  decoder: Decoder,
  encoder: Encoder,
  streams: Streams,
  ready: VecDeque<u32>,
  recent_resets: RecentResets,
  /// Streams the peer reset; anything it still sends on them is a `STREAM_CLOSED` error.
  peer_resets: RecentResets,
  last_stream_id: u32,
  recv_window: i64,
  unreleased: u32,
  send_window: i64,
  /// DATA bytes of every stream that flow control holds back.
  held: usize,
  /// Bumped, wrapping, each time window credit from the peer let held bytes out.
  credited: u32,
  /// `credited` at the last call of [`Self::stalled`].
  seen_credit: u32,
  block: Option<Block>,
  calm: Calm,
  leaving: Leaving,
  /// Payload of our PING still waiting for its ACK.
  ping: Option<[u8; 8]>,
}

impl Connection {
  /// Starts a connection; our SETTINGS go out first, before the client preface arrives.
  #[must_use]
  pub fn new(config: Config) -> Self {
    let mut conn = Self {
      config,
      phase: Phase::Preface,
      input: BytesMut::new(),
      output: Output::default(),
      remote: Settings::default(),
      decoder: Decoder::new(
        config.header_table_size as usize,
        config.max_header_list_size as usize,
      ),
      encoder: Encoder::new(4096),
      streams: Streams::default(),
      ready: VecDeque::new(),
      recent_resets: RecentResets::default(),
      peer_resets: RecentResets::default(),
      last_stream_id: 0,
      recv_window: 65_535,
      unreleased: 0,
      send_window: 65_535,
      held: 0,
      credited: 0,
      seen_credit: 0,
      block: None,
      calm: Calm::default(),
      leaving: Leaving::No,
      ping: None,
    };
    let local = Settings {
      header_table_size: config.header_table_size,
      enable_push: false,
      max_concurrent_streams: Some(config.max_concurrent_streams),
      initial_window_size: config.initial_window_size,
      max_frame_size: config.max_frame_size,
      max_header_list_size: Some(config.max_header_list_size),
      enable_connect_protocol: config.enable_connect_protocol,
    };
    frame::settings(conn.output.buf(), &local.changed());
    if let Some(increment) = config.connection_window_size.checked_sub(65_535)
      && increment > 0
    {
      frame::window_update(conn.output.buf(), 0, increment);
      conn.recv_window += i64::from(increment);
    }
    conn
  }

  /// The buffer the adapter reads socket bytes into before calling [`Self::process`].
  pub fn input(&mut self) -> &mut BytesMut {
    &mut self.input
  }

  /// Bytes to write to the socket; borrowing them also resets the control-frame flood counter.
  pub fn output(&mut self) -> &mut Output {
    self.calm.control = 0;
    &mut self.output
  }

  /// Bytes the socket has not taken yet.
  #[must_use]
  pub fn backlog(&self) -> usize {
    self.output.len()
  }

  /// Streams opened by the peer that have not finished yet.
  #[must_use]
  pub fn active_streams(&self) -> usize {
    self.streams.len()
  }

  /// Gives back the room in the stream table that streams no longer open still take.
  pub fn shrink_to_fit(&mut self) {
    self.streams.shrink_to_fit();
  }

  /// Lends the stream table of a connection without streams to others on this thread.
  pub fn rest(&mut self) {
    if self.streams.is_empty() {
      pool::give_back_streams(&mut self.streams);
    }
  }

  /// Frees the input, tables and streams of a connection that is over and whose output was
  /// written; it decodes and sends nothing more.
  pub fn shed(&mut self) {
    if !matches!(self.phase, Phase::Closed(_)) {
      self.phase = Phase::Closed(Reason::NO_ERROR);
    }
    self.input = BytesMut::new();
    self.decoder = Decoder::new(0, 0);
    self.encoder = Encoder::new(0);
    self.streams = Streams::default();
    self.ready = VecDeque::new();
    self.held = 0;
    self.block = None;
  }

  /// Decodes everything buffered in [`Self::input`] and appends what happened to `events`.
  ///
  /// # Errors
  ///
  /// [`Closed`] once the connection has failed or finished; flush the output, then close.
  pub fn process(&mut self, events: &mut Vec<Event>) -> Result<(), Closed> {
    if let Phase::Closed(reason) = self.phase {
      return Err(Closed(reason));
    }
    if self.phase == Phase::Preface {
      if self.input.len() < frame::PREFACE.len() {
        return if frame::PREFACE.starts_with(&self.input[..]) {
          Ok(())
        } else {
          Err(self.fail(Reason::PROTOCOL_ERROR))
        };
      }
      if &self.input[..frame::PREFACE.len()] != frame::PREFACE {
        return Err(self.fail(Reason::PROTOCOL_ERROR));
      }
      let _ = self.input.split_to(frame::PREFACE.len());
      self.phase = Phase::Settings;
    }
    loop {
      match frame::decode(&mut self.input, self.config.max_frame_size) {
        Ok(None) => break,
        Ok(Some(frame)) => {
          if let Err(reason) = self.on_frame(frame, events) {
            return Err(self.fail(reason));
          }
        }
        Err(frame::FrameError::Connection(reason)) => return Err(self.fail(reason)),
        Err(frame::FrameError::Stream { stream_id, reason }) => {
          // No frame may take the place of the first SETTINGS or of a CONTINUATION.
          if self.phase == Phase::Settings || self.block.is_some() {
            return Err(self.fail(Reason::PROTOCOL_ERROR));
          }
          if let Err(reason) = self.reset_stream(stream_id, reason, events) {
            return Err(self.fail(reason));
          }
        }
      }
    }
    if self.leaving == Leaving::Heard {
      self.finish_shutdown();
    }
    self.flush_connection_window();
    Ok(())
  }

  /// Returns `len` bytes of a stream's request body to flow control once the application
  /// has consumed them.
  pub fn release(&mut self, stream_id: u32, len: usize) {
    let len = u32::try_from(len).unwrap_or(u32::MAX);
    self.unreleased = self.unreleased.saturating_add(len);
    let threshold = self.config.initial_window_size / 2;
    if let Some(stream) = self.streams.get_mut(&stream_id)
      && stream.recv == Recv::Open
    {
      stream.unreleased = stream.unreleased.saturating_add(len);
      if stream.unreleased >= threshold {
        frame::window_update(self.output.buf(), stream_id, stream.unreleased);
        stream.recv_window += i64::from(stream.unreleased);
        stream.unreleased = 0;
      }
    }
    self.flush_connection_window();
  }

  /// Drops the rest of this stream's request body, still checked against its `content-length`.
  /// With the response complete and the window used up, the peer gets `RST_STREAM(NO_ERROR)`.
  pub fn stop_receiving(&mut self, stream_id: u32) {
    if let Some(stream) = self.streams.get_mut(&stream_id)
      && stream.recv == Recv::Open
    {
      stream.recv = Recv::Discarding;
      self.finish_if_done(stream_id);
    }
  }

  /// Sends a keep-alive PING unless one is still unanswered; returns whether it went out.
  pub fn ping(&mut self) -> bool {
    if self.ping.is_some() || matches!(self.phase, Phase::Closed(_)) {
      return false;
    }
    let payload = *b"tako-pin";
    frame::ping(self.output.buf(), false, payload);
    self.ping = Some(payload);
    true
  }

  /// No new stream is served any more: a shutdown got that far, or the connection failed.
  #[must_use]
  pub fn is_going_away(&self) -> bool {
    matches!(self.leaving, Leaving::Past(_)) || matches!(self.phase, Phase::Closed(_))
  }

  /// A shutdown started, and the peer has not said yet that it knows.
  #[must_use]
  pub fn is_leaving(&self) -> bool {
    self.leaving == Leaving::Told && !matches!(self.phase, Phase::Closed(_))
  }

  /// Starts a graceful shutdown: asks the peer for no new streams. Those it opened before it
  /// heard are served, as RFC 9113, section 6.8 has it; its answer ends that.
  pub fn shutdown(&mut self) {
    if self.leaving == Leaving::No && !matches!(self.phase, Phase::Closed(_)) {
      self.leaving = Leaving::Told;
      frame::goaway(self.output.buf(), MAX_ID, Reason::NO_ERROR, b"");
      frame::ping(self.output.buf(), false, LEAVE);
    }
  }

  /// Ends a started shutdown's wait for the peer: only the streams seen so far finish.
  pub fn finish_shutdown(&mut self) {
    if matches!(self.leaving, Leaving::Told | Leaving::Heard) {
      let last = self.last_stream_id;
      self.leaving = Leaving::Past(last);
      frame::goaway(self.output.buf(), last, Reason::NO_ERROR, b"");
    }
  }

  fn flush_connection_window(&mut self) {
    if self.unreleased >= self.config.connection_window_size / 2 {
      frame::window_update(self.output.buf(), 0, self.unreleased);
      self.recv_window += i64::from(self.unreleased);
      self.unreleased = 0;
    }
  }

  fn fail(&mut self, reason: Reason) -> Closed {
    self.block = None;
    self.input = BytesMut::new();
    if !matches!(self.phase, Phase::Closed(_)) {
      frame::goaway(self.output.buf(), self.last_stream_id, reason, b"");
      self.phase = Phase::Closed(reason);
    }
    Closed(reason)
  }
}
