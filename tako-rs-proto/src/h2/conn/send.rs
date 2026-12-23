use bytes::Bytes;

use super::Connection;
use super::stream::Pending;
use super::stream::Recv;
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
    let buf = &mut self.header_buf;
    self.encoder.begin(buf);
    self.encoder.status(status, buf);
    for (name, value, sensitive) in fields {
      self.encoder.field(name, value, sensitive, buf);
    }
    frame::headers(
      self.output.buf(),
      stream_id,
      buf,
      end_stream,
      self.remote.max_frame_size,
    );
    buf.clear();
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
    self.queue(stream_id, end_stream, |stream| {
      stream.queued += data.len();
      Pending::Data(data, end_stream)
    })
  }

  /// Queues trailers, which also end the response.
  ///
  /// # Errors
  ///
  /// [`StreamGone`] when the stream is reset or its response already ended.
  pub fn send_trailers(
    &mut self,
    stream_id: u32,
    fields: Vec<(Bytes, Bytes, bool)>,
  ) -> Result<(), StreamGone> {
    self.queue(stream_id, true, |_| Pending::Trailers(fields))
  }

  /// DATA bytes of a response still waiting for flow control.
  #[must_use]
  pub fn queued(&self, stream_id: u32) -> Option<usize> {
    self.streams.get(&stream_id).map(|stream| stream.queued)
  }

  /// Cancels a stream from this side, for example when its handler fails.
  pub fn reset(&mut self, stream_id: u32, reason: Reason) {
    if self.streams.remove(&stream_id).is_some() {
      self.send_reset(stream_id, reason);
    }
  }

  fn queue(
    &mut self,
    stream_id: u32,
    end_stream: bool,
    item: impl FnOnce(&mut super::stream::Stream) -> Pending,
  ) -> Result<(), StreamGone> {
    let stream = self
      .streams
      .get_mut(&stream_id)
      .filter(|stream| stream.send_open)
      .ok_or(StreamGone)?;
    if end_stream {
      stream.send_open = false;
    }
    let pending = item(stream);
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
          self.output.push(chunk);
          if last {
            stream.pending.pop_front();
          }
          self.ready.rotate_left(1);
        }
        Some(Pending::Trailers(_)) => {
          let Some(Pending::Trailers(fields)) = stream.pending.pop_front() else {
            continue;
          };
          let buf = &mut self.header_buf;
          self.encoder.begin(buf);
          for (name, value, sensitive) in &fields {
            self.encoder.field(name, value, *sensitive, buf);
          }
          frame::headers(self.output.buf(), id, buf, true, self.remote.max_frame_size);
          buf.clear();
        }
      }
    }
  }

  /// Drops a stream once both sides are done; each clean finish earns back reset budget.
  pub(super) fn finish_if_done(&mut self, id: u32) {
    let Some(stream) = self.streams.get(&id) else {
      return;
    };
    if stream.is_done() {
      self.streams.remove(&id);
      self.calm.resets = self.calm.resets.saturating_sub(1);
    } else if stream.recv == Recv::Discarding
      && stream.recv_window <= 0
      && !stream.send_open
      && stream.pending.is_empty()
    {
      self.streams.remove(&id);
      self.send_reset(id, Reason::NO_ERROR);
    }
  }

  /// Answers a request that will not reach the application, then stops its upload.
  pub(super) fn reject(&mut self, id: u32, status: u16, end_stream: bool) {
    let buf = &mut self.header_buf;
    self.encoder.begin(buf);
    self.encoder.status(status, buf);
    frame::headers(self.output.buf(), id, buf, true, self.remote.max_frame_size);
    buf.clear();
    if end_stream {
      self.recent_resets.insert(id);
    } else {
      self.send_reset(id, Reason::NO_ERROR);
    }
  }
}
