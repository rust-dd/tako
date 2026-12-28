use bytes::Bytes;
use bytes::BytesMut;

use super::Block;
use super::Connection;
use super::Event;
use super::LEAVE;
use super::Leaving;
use super::Phase;
use super::pool::take_streams;
use super::stream::Recv;
use super::stream::Stream;
use crate::fields::Section;
use crate::h2::Reason;
use crate::h2::frame;
use crate::h2::frame::Data;
use crate::h2::frame::Frame;
use crate::h2::frame::Headers;
use crate::h2::frame::SettingsFrame;
use crate::h2::frame::SettingsParams;
use crate::h2::settings::HEADER_TABLE_SIZE;
use crate::h2::settings::INITIAL_WINDOW_SIZE;
use crate::h2::settings::MAX_WINDOW_SIZE;

const MAX_EMPTY_DATA: u32 = 100;
const MAX_PENDING_CONTROL: u32 = 1000;

impl Connection {
  pub(super) fn on_frame(&mut self, frame: Frame, events: &mut Vec<Event>) -> Result<(), Reason> {
    if let Some(block) = &self.block {
      return match frame {
        Frame::Continuation {
          stream_id,
          block: fragment,
          end_headers,
        } if stream_id == block.stream_id => self.on_continuation(&fragment, end_headers, events),
        _ => Err(Reason::PROTOCOL_ERROR),
      };
    }
    if self.phase == Phase::Settings {
      if !matches!(frame, Frame::Settings(SettingsFrame::Params(_))) {
        return Err(Reason::PROTOCOL_ERROR);
      }
      self.phase = Phase::Open;
    }
    match frame {
      Frame::Data(data) => self.on_data(data, events),
      Frame::Headers(headers) => self.on_headers(headers, events),
      Frame::Priority { .. } | Frame::Unknown { .. } => Ok(()),
      Frame::Ping { ack: true, payload } => {
        if self.ping == Some(payload) {
          self.ping = None;
        } else if payload == LEAVE && self.leaving == Leaving::Told {
          self.leaving = Leaving::Heard;
        }
        Ok(())
      }
      Frame::RstStream { stream_id, reason } => self.on_rst(stream_id, reason, events),
      Frame::Settings(SettingsFrame::Ack) => Ok(()),
      Frame::Settings(SettingsFrame::Params(params)) => self.on_settings(&params),
      Frame::Ping {
        ack: false,
        payload,
      } => {
        self.count_control()?;
        frame::ping(self.output.buf(), true, payload);
        Ok(())
      }
      Frame::GoAway {
        last_stream_id,
        reason,
        ..
      } => {
        events.push(Event::GoAway {
          last_stream_id,
          reason,
        });
        Ok(())
      }
      Frame::WindowUpdate {
        stream_id,
        increment,
      } => self.on_window_update(stream_id, increment, events),
      Frame::PushPromise { .. } | Frame::Continuation { .. } => Err(Reason::PROTOCOL_ERROR),
    }
  }

  fn on_data(&mut self, data: Data, events: &mut Vec<Event>) -> Result<(), Reason> {
    let id = data.stream_id;
    let flow = i64::from(data.flow_len);
    if flow > self.recv_window {
      return Err(Reason::FLOW_CONTROL_ERROR);
    }
    self.recv_window -= flow;
    let Some(stream) = self.streams.get_mut(&id) else {
      self.unreleased += data.flow_len;
      if id > self.last_stream_id {
        return Err(Reason::PROTOCOL_ERROR);
      }
      if self.peer_resets.contains(id) || !self.recent_resets.contains(id) {
        return self.stream_error(id, Reason::STREAM_CLOSED);
      }
      return Ok(());
    };
    let error = if stream.recv == Recv::Closed {
      Some(Reason::STREAM_CLOSED)
    } else if flow > stream.recv_window {
      Some(Reason::FLOW_CONTROL_ERROR)
    } else {
      None
    };
    if let Some(reason) = error {
      self.unreleased += data.flow_len;
      return self.reset_stream(id, reason, events);
    }
    stream.recv_window -= flow;
    stream.received += data.payload.len() as u64;
    let length_error = stream.expected_len.is_some_and(|expected| {
      stream.received > expected || (data.end_stream && stream.received != expected)
    });
    if length_error {
      self.unreleased += data.flow_len;
      return self.reset_stream(id, Reason::PROTOCOL_ERROR, events);
    }
    if data.payload.is_empty() && !data.end_stream {
      self.calm.empty_data += 1;
      if self.calm.empty_data > MAX_EMPTY_DATA {
        return Err(Reason::ENHANCE_YOUR_CALM);
      }
    }
    let discarding = stream.recv == Recv::Discarding;
    if data.end_stream {
      stream.recv = Recv::Closed;
    }
    if discarding {
      self.unreleased += data.flow_len;
      self.finish_if_done(id);
      return Ok(());
    }
    let padding = data.flow_len as usize - data.payload.len();
    if !data.payload.is_empty() || data.end_stream {
      events.push(Event::Data {
        stream_id: id,
        data: data.payload,
        end_stream: data.end_stream,
      });
    }
    if padding > 0 {
      self.release(id, padding);
    }
    self.finish_if_done(id);
    Ok(())
  }

  fn on_headers(&mut self, headers: Headers, events: &mut Vec<Event>) -> Result<(), Reason> {
    let id = headers.stream_id;
    if id.is_multiple_of(2) {
      return Err(Reason::PROTOCOL_ERROR);
    }
    if !self.streams.contains_key(&id) {
      if id > self.last_stream_id {
        self.last_stream_id = id;
      } else if self.peer_resets.contains(id) {
        return Err(Reason::STREAM_CLOSED);
      } else if !self.recent_resets.contains(id) {
        return Err(Reason::PROTOCOL_ERROR);
      }
    }
    if headers.end_headers {
      return self.on_block(id, &headers.block, headers.end_stream, events);
    }
    if headers.block.len() > self.block_limit() {
      return Err(Reason::ENHANCE_YOUR_CALM);
    }
    self.block = Some(Block {
      stream_id: id,
      buf: BytesMut::from(&headers.block[..]),
      end_stream: headers.end_stream,
    });
    Ok(())
  }

  fn on_continuation(
    &mut self,
    fragment: &[u8],
    end_headers: bool,
    events: &mut Vec<Event>,
  ) -> Result<(), Reason> {
    let limit = self.block_limit();
    let Some(block) = self.block.as_mut() else {
      return Err(Reason::PROTOCOL_ERROR);
    };
    let needed = block.buf.len() + fragment.len();
    if needed > limit {
      return Err(Reason::ENHANCE_YOUR_CALM);
    }
    if block.buf.capacity() < needed {
      // Doubling, but never past the limit, as a flood of fragments fills every block to it.
      let mut grown = BytesMut::with_capacity((block.buf.capacity() * 2).clamp(needed, limit));
      grown.extend_from_slice(&block.buf);
      block.buf = grown;
    }
    block.buf.extend_from_slice(fragment);
    if !end_headers {
      return Ok(());
    }
    let Some(block) = self.block.take() else {
      return Err(Reason::PROTOCOL_ERROR);
    };
    self.on_block(
      block.stream_id,
      &block.buf.freeze(),
      block.end_stream,
      events,
    )
  }

  fn on_block(
    &mut self,
    id: u32,
    block: &Bytes,
    end_stream: bool,
    events: &mut Vec<Event>,
  ) -> Result<(), Reason> {
    let mut section = Section::default();
    let fits = self
      .decoder
      .decode(block, &mut section)
      .map_err(|_| Reason::COMPRESSION_ERROR)?;
    if let Some(stream) = self.streams.get_mut(&id) {
      let complete = stream
        .expected_len
        .is_none_or(|expected| expected == stream.received);
      let trailers = match section.into_trailers() {
        _ if stream.recv == Recv::Closed => Err(Reason::STREAM_CLOSED),
        Ok(_) if end_stream && complete && !fits => Err(Reason::ENHANCE_YOUR_CALM),
        Ok(fields) if end_stream && complete => Ok(fields),
        _ => Err(Reason::PROTOCOL_ERROR),
      };
      let fields = match trailers {
        Ok(fields) => fields,
        Err(reason) => return self.reset_stream(id, reason, events),
      };
      let discarding = stream.recv == Recv::Discarding;
      stream.recv = Recv::Closed;
      if discarding {
        self.finish_if_done(id);
        return Ok(());
      }
      events.push(Event::Trailers {
        stream_id: id,
        fields,
      });
      self.finish_if_done(id);
      return Ok(());
    }
    if id != self.last_stream_id || self.recent_resets.contains(id) {
      return Ok(());
    }
    if matches!(self.leaving, Leaving::Past(last) if id > last) {
      return Ok(());
    }
    if self.streams.len() >= self.config.max_concurrent_streams as usize {
      self.send_reset(id, Reason::REFUSED_STREAM);
      return Ok(());
    }
    if !fits {
      self.reject(id, 431, end_stream);
      return Ok(());
    }
    let Ok((head, expected_len)) = section.into_request(self.config.enable_connect_protocol) else {
      return self.stream_error(id, Reason::PROTOCOL_ERROR);
    };
    if end_stream && expected_len.is_some_and(|len| len > 0) {
      return self.stream_error(id, Reason::PROTOCOL_ERROR);
    }
    let mut stream = Stream::new(
      self.config.initial_window_size,
      self.remote.initial_window_size,
    );
    stream.expected_len = expected_len;
    stream.recv = if end_stream { Recv::Closed } else { Recv::Open };
    if self.streams.capacity() == 0 {
      self.streams = take_streams();
    }
    self.streams.insert(id, stream);
    events.push(Event::Request {
      stream_id: id,
      head,
      end_stream,
    });
    Ok(())
  }

  fn on_rst(&mut self, id: u32, reason: Reason, events: &mut Vec<Event>) -> Result<(), Reason> {
    if id > self.last_stream_id {
      return Err(Reason::PROTOCOL_ERROR);
    }
    self.peer_resets.insert(id);
    if let Some(stream) = self.remove_stream(id) {
      if stream.send_open || !stream.pending.is_empty() {
        self.count_reset()?;
      }
      events.push(Event::Reset {
        stream_id: id,
        reason,
      });
    }
    Ok(())
  }

  fn on_settings(&mut self, params: &SettingsParams) -> Result<(), Reason> {
    for (id, value) in params.iter() {
      let before = self.remote.initial_window_size;
      self.remote.apply(id, value)?;
      if id == INITIAL_WINDOW_SIZE {
        let delta = i64::from(self.remote.initial_window_size) - i64::from(before);
        for stream in self.streams.values_mut() {
          stream.send_window += delta;
          if stream.send_window > i64::from(MAX_WINDOW_SIZE) {
            return Err(Reason::FLOW_CONTROL_ERROR);
          }
        }
      } else if id == HEADER_TABLE_SIZE {
        self.encoder.set_max_table_size(value as usize);
      }
    }
    self.count_control()?;
    frame::settings_ack(self.output.buf());
    self.wake_blocked();
    Ok(())
  }

  fn on_window_update(
    &mut self,
    id: u32,
    increment: u32,
    events: &mut Vec<Event>,
  ) -> Result<(), Reason> {
    if id == 0 {
      self.send_window += i64::from(increment);
      if self.send_window > i64::from(MAX_WINDOW_SIZE) {
        return Err(Reason::FLOW_CONTROL_ERROR);
      }
      self.flush_credit();
      return Ok(());
    }
    if id > self.last_stream_id {
      return Err(Reason::PROTOCOL_ERROR);
    }
    let Some(stream) = self.streams.get_mut(&id) else {
      return Ok(());
    };
    stream.send_window += i64::from(increment);
    if stream.send_window > i64::from(MAX_WINDOW_SIZE) {
      return self.reset_stream(id, Reason::FLOW_CONTROL_ERROR, events);
    }
    if !stream.pending.is_empty() && !stream.ready {
      stream.ready = true;
      self.ready.push_back(id);
    }
    self.flush_credit();
    Ok(())
  }

  /// Resets a stream after a stream error, telling the adapter if it knew the stream.
  pub(super) fn reset_stream(
    &mut self,
    id: u32,
    reason: Reason,
    events: &mut Vec<Event>,
  ) -> Result<(), Reason> {
    if self.remove_stream(id).is_some() {
      events.push(Event::Reset {
        stream_id: id,
        reason,
      });
    }
    self.stream_error(id, reason)
  }

  /// Resets a stream the peer got wrong. Each reset counts against the same budget as the
  /// peer's own, or it could make this side do the work instead (CVE-2025-8671).
  fn stream_error(&mut self, id: u32, reason: Reason) -> Result<(), Reason> {
    self.send_reset(id, reason);
    self.count_reset()
  }

  pub(super) fn send_reset(&mut self, id: u32, reason: Reason) {
    frame::rst_stream(self.output.buf(), id, reason);
    self.recent_resets.insert(id);
  }

  fn count_control(&mut self) -> Result<(), Reason> {
    self.calm.control += 1;
    if self.calm.control > MAX_PENDING_CONTROL {
      return Err(Reason::ENHANCE_YOUR_CALM);
    }
    Ok(())
  }

  fn count_reset(&mut self) -> Result<(), Reason> {
    self.calm.resets += 1;
    let limit = (self.config.max_concurrent_streams * 2).max(100);
    if self.calm.resets > limit {
      return Err(Reason::ENHANCE_YOUR_CALM);
    }
    Ok(())
  }

  fn block_limit(&self) -> usize {
    (self.config.max_header_list_size as usize)
      .saturating_mul(2)
      .max(16 << 10)
  }

  /// Streams whose own window opened through a SETTINGS change rejoin the send queue.
  fn wake_blocked(&mut self) {
    for (&id, stream) in &mut self.streams {
      if !stream.pending.is_empty() && !stream.ready && stream.send_window > 0 {
        stream.ready = true;
        self.ready.push_back(id);
      }
    }
    self.flush_credit();
  }
}
