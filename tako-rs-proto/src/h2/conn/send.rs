use bytes::Bytes;

use super::Connection;
use super::output::COPY_LIMIT;
use super::stream::Pending;
use super::stream::Recv;
use super::stream::Stream;
use crate::h2::Reason;
use crate::h2::frame;

/// The stream can no longer be written: it was reset, finished, or never opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamGone;

impl Connection {
  /// Writes the response head at once; `fields` names must be lowercase.
  ///
  /// # Errors
  ///
  /// [`StreamGone`] when the stream is reset or its response already ended.
  pub fn send_headers<'a>(
    &mut self,
    stream_id: u32,
    status: u16,
    fields: impl IntoIterator<Item = (&'a [u8], &'a [u8], bool)>,
    end_stream: bool,
  ) -> Result<(), StreamGone> {
    let stream = self
      .streams
      .get_mut(&stream_id)
      .filter(|stream| stream.send_open)
      .ok_or(StreamGone)?;
    if end_stream {
      stream.send_open = false;
    }
    let max_frame = self.remote.max_frame_size;
    frame::headers(self.output.buf(), stream_id, end_stream, max_frame, |buf| {
      self.encoder.begin(buf);
      self.encoder.status(status, buf);
      for (name, value, sensitive) in fields {
        self.encoder.field(name, value, sensitive, buf);
      }
    });
    self.finish_if_done(stream_id);
    Ok(())
  }

  /// Queues body bytes; they go out as flow control allows.
  ///
  /// # Errors
  ///
  /// [`StreamGone`] when the stream is reset or its response already ended.
  pub fn send_data(
    &mut self,
    stream_id: u32,
    data: Bytes,
    end_stream: bool,
  ) -> Result<(), StreamGone> {
    if self.data_now(stream_id, data.len(), end_stream)? {
      self.output.push(data);
      self.data_sent(stream_id, end_stream);
      return Ok(());
    }
    self.queue(stream_id, end_stream, Pending::Data(data, end_stream))
  }

  /// [`send_data`](Self::send_data) for bytes the caller owns, copied out when they are small.
  ///
  /// # Errors
  ///
  /// [`StreamGone`] when the stream is reset or its response already ended.
  pub fn send_data_owned(
    &mut self,
    stream_id: u32,
    data: Vec<u8>,
    end_stream: bool,
  ) -> Result<(), StreamGone> {
    if data.len() > COPY_LIMIT || !self.data_now(stream_id, data.len(), end_stream)? {
      return self.send_data(stream_id, Bytes::from(data), end_stream);
    }
    self.output.push_slice(&data);
    self.data_sent(stream_id, end_stream);
    Ok(())
  }

  /// Writes the head of a `len`-byte DATA frame if it can go out at once, so the stream's queue
  /// is never allocated; the payload must follow it.
  fn data_now(&mut self, stream_id: u32, len: usize, end_stream: bool) -> Result<bool, StreamGone> {
    let max_frame = self.remote.max_frame_size as usize;
    let stream = self
      .streams
      .get_mut(&stream_id)
      .filter(|stream| stream.send_open)
      .ok_or(StreamGone)?;
    let fits = len == 0
      || (len <= max_frame
        && self.ready.is_empty()
        && len as i64 <= self.send_window.min(stream.send_window));
    if !stream.pending.is_empty() || !fits {
      return Ok(false);
    }
    if end_stream {
      stream.send_open = false;
    }
    if len > 0 {
      frame::data_head(self.output.buf(), stream_id, len, end_stream);
      self.send_window -= len as i64;
      stream.send_window -= len as i64;
    } else if end_stream {
      frame::data_head(self.output.buf(), stream_id, 0, true);
    }
    Ok(true)
  }

  fn data_sent(&mut self, stream_id: u32, end_stream: bool) {
    if end_stream {
      self.finish_if_done(stream_id);
    }
  }

  /// Writes trailers, which also end the response; they are copied only when queued behind
  /// data. `fields` names must be lowercase.
  ///
  /// # Errors
  ///
  /// [`StreamGone`] when the stream is reset or its response already ended.
  pub fn send_trailers<'a>(
    &mut self,
    stream_id: u32,
    fields: impl IntoIterator<Item = (&'a [u8], &'a [u8], bool)>,
  ) -> Result<(), StreamGone> {
    let stream = self
      .streams
      .get_mut(&stream_id)
      .filter(|stream| stream.send_open)
      .ok_or(StreamGone)?;
    if !stream.pending.is_empty() {
      let fields = fields
        .into_iter()
        .map(|(name, value, sensitive)| {
          (
            Bytes::copy_from_slice(name),
            Bytes::copy_from_slice(value),
            sensitive,
          )
        })
        .collect();
      return self.queue(stream_id, true, Pending::Trailers(fields));
    }
    stream.send_open = false;
    self.write_trailers(stream_id, fields);
    self.finish_if_done(stream_id);
    Ok(())
  }

  fn write_trailers<'a>(
    &mut self,
    stream_id: u32,
    fields: impl IntoIterator<Item = (&'a [u8], &'a [u8], bool)>,
  ) {
    let max_frame = self.remote.max_frame_size;
    frame::headers(self.output.buf(), stream_id, true, max_frame, |buf| {
      self.encoder.begin(buf);
      for (name, value, sensitive) in fields {
        self.encoder.field(name, value, sensitive, buf);
      }
    });
  }

  /// DATA bytes of a response still waiting for flow control.
  #[must_use]
  pub fn queued(&self, stream_id: u32) -> Option<usize> {
    self.streams.get(&stream_id).map(|stream| stream.queued)
  }

  /// DATA bytes of every stream that the peer's flow-control windows hold back.
  #[must_use]
  pub fn held(&self) -> usize {
    self.held
  }

  /// Bumped, wrapping, each time window credit from the peer let held bytes out.
  #[must_use]
  pub fn credited(&self) -> u32 {
    self.credited
  }

  /// Streams whose queued bytes no window let out for `calls` calls of this in a row, for the
  /// caller to reset. One that waits for its turn at the connection's window does not count.
  pub fn stalled(&mut self, calls: u8) -> Vec<u32> {
    let still = std::mem::replace(&mut self.seen_credit, self.credited) == self.credited;
    let mut stalled = Vec::<u32>::new();
    for (&id, stream) in &mut self.streams {
      if stream.queued == 0 || !still && stream.send_window > 0 {
        continue;
      }
      stream.quiet = stream.quiet.saturating_add(1);
      if stream.quiet >= calls {
        stalled.push(id);
      }
    }
    stalled
  }

  /// Cancels a stream from this side, for example when its handler fails.
  pub fn reset(&mut self, stream_id: u32, reason: Reason) {
    if self.remove_stream(stream_id).is_some() {
      self.send_reset(stream_id, reason);
    }
  }

  /// Forgets a stream and the bytes it held.
  pub(super) fn remove_stream(&mut self, id: u32) -> Option<Stream> {
    let stream = self.streams.remove(&id)?;
    self.held -= stream.queued;
    Some(stream)
  }

  fn queue(
    &mut self,
    stream_id: u32,
    end_stream: bool,
    pending: Pending,
  ) -> Result<(), StreamGone> {
    let stream = self
      .streams
      .get_mut(&stream_id)
      .filter(|stream| stream.send_open)
      .ok_or(StreamGone)?;
    if end_stream {
      stream.send_open = false;
    }
    if let Pending::Data(data, _) = &pending {
      stream.queued += data.len();
      self.held += data.len();
    }
    stream.pending.push_back(pending);
    if !stream.ready {
      stream.ready = true;
      self.ready.push_back(stream_id);
    }
    self.flush();
    Ok(())
  }

  /// Writes queued frames round-robin, one DATA frame per stream per turn, within the
  /// connection and stream windows.
  pub(super) fn flush(&mut self) {
    let max_frame = self.remote.max_frame_size as usize;
    while let Some(&id) = self.ready.front() {
      let Some(stream) = self.streams.get_mut(&id) else {
        self.ready.pop_front();
        continue;
      };
      match stream.pending.front_mut() {
        None => {
          stream.ready = false;
          self.ready.pop_front();
          self.finish_if_done(id);
        }
        Some(Pending::Data(data, end)) if data.is_empty() => {
          if *end {
            frame::data_head(self.output.buf(), id, 0, true);
          }
          stream.pending.pop_front();
        }
        Some(Pending::Data(data, end)) => {
          if self.send_window <= 0 {
            break;
          }
          if stream.send_window <= 0 {
            stream.ready = false;
            self.ready.pop_front();
            continue;
          }
          let window = self.send_window.min(stream.send_window) as usize;
          let chunk = data.split_to(data.len().min(max_frame).min(window));
          let last = data.is_empty();
          frame::data_head(self.output.buf(), id, chunk.len(), last && *end);
          self.send_window -= chunk.len() as i64;
          stream.send_window -= chunk.len() as i64;
          stream.queued -= chunk.len();
          stream.quiet = 0;
          self.held -= chunk.len();
          self.output.push(chunk);
          if last {
            stream.pending.pop_front();
          }
          // An end or trailers need no window, so they follow even if this used it up.
          if matches!(stream.pending.front(), Some(Pending::Data(data, _)) if !data.is_empty()) {
            self.ready.rotate_left(1);
          }
        }
        Some(Pending::Trailers(_)) => {
          let Some(Pending::Trailers(fields)) = stream.pending.pop_front() else {
            continue;
          };
          let fields = fields
            .iter()
            .map(|(name, value, sensitive)| (&name[..], &value[..], *sensitive));
          self.write_trailers(id, fields);
        }
      }
    }
  }

  /// Flushes after the peer opened a window, noting whether that let held bytes out.
  pub(super) fn flush_credit(&mut self) {
    let held = self.held;
    self.flush();
    if self.held < held {
      self.credited = self.credited.wrapping_add(1);
    }
  }

  /// Drops a stream once both sides are done; each clean finish earns back reset budget.
  pub(super) fn finish_if_done(&mut self, id: u32) {
    let Some(stream) = self.streams.get(&id) else {
      return;
    };
    if stream.is_done() {
      self.remove_stream(id);
      self.calm.resets = self.calm.resets.saturating_sub(1);
    } else if stream.recv == Recv::Discarding
      && stream.recv_window <= 0
      && !stream.send_open
      && stream.pending.is_empty()
    {
      // Any earlier, and the client would lose the response (RFC 9113, section 8.1).
      self.remove_stream(id);
      self.send_reset(id, Reason::NO_ERROR);
    }
  }

  /// Answers a request that will not reach the application, then stops its upload.
  pub(super) fn reject(&mut self, id: u32, status: u16, end_stream: bool) {
    let max_frame = self.remote.max_frame_size;
    frame::headers(self.output.buf(), id, true, max_frame, |buf| {
      self.encoder.begin(buf);
      self.encoder.status(status, buf);
    });
    if end_stream {
      self.recent_resets.insert(id);
    } else {
      self.send_reset(id, Reason::NO_ERROR);
    }
  }
}
