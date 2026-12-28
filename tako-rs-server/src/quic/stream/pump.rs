use std::sync::Arc;
use std::task::Waker;

use bytes::Bytes;
use quinn_proto::Dir;
use quinn_proto::ReadError;
use quinn_proto::StreamId;
use quinn_proto::VarInt;
use quinn_proto::WriteError;

use super::BidiStream;
use super::RecvStream;
use super::SendStream;
use super::Shared;
use super::WINDOW;
use crate::quic::Quic;

/// The driver's side of a stream, which moves its bytes between QUIC and the handles.
pub(crate) struct Pump {
  shared: Arc<Shared>,
  reading: bool,
  writing: bool,
  /// The connection knows that the reader is behind.
  behind: bool,
}

impl Pump {
  /// A stream the peer opened, with the bytes that came behind its header.
  pub(crate) fn accepted(id: StreamId, rest: &[u8], driver: Waker) -> Self {
    let shared = Shared::new(driver, None);
    if !rest.is_empty() {
      shared.lock().received(Bytes::copy_from_slice(rest));
    }
    Self {
      shared,
      reading: true,
      writing: id.dir() == Dir::Bi,
      behind: false,
    }
  }

  /// A stream this side opened, whose send side starts with `header`.
  pub(crate) fn opened(id: StreamId, header: Option<Bytes>, driver: Waker) -> Self {
    Self {
      shared: Shared::new(driver, header),
      reading: id.dir() == Dir::Bi,
      writing: true,
      behind: false,
    }
  }

  pub(crate) fn bidi(&self) -> BidiStream {
    BidiStream::new(&self.shared)
  }

  pub(crate) fn recv(&self) -> RecvStream {
    RecvStream::new(&self.shared)
  }

  pub(crate) fn send(&self) -> SendStream {
    SendStream::new(&self.shared)
  }

  /// Moves bytes both ways as far as QUIC and the handles allow; `true` once both are done.
  pub(crate) fn pump(&mut self, quic: &mut Quic, id: StreamId) -> bool {
    let mut state = self.shared.lock();
    if self.reading && state.reader_gone {
      let _ = quic.recv_stream(id).stop(VarInt::from_u32(0));
      self.reading = false;
    }
    if self.reading {
      let before = state.recv_len;
      match quic.recv_stream(id).read(true) {
        Ok(mut chunks) => loop {
          if state.recv_len >= WINDOW {
            state.recv_blocked = true;
            break;
          }
          match chunks.next(WINDOW) {
            // A copy, so a held chunk does not pin the receive buffer it came in.
            Ok(Some(chunk)) => state.received(Bytes::copy_from_slice(&chunk.bytes)),
            Ok(None) => {
              state.fin = true;
              break;
            }
            Err(ReadError::Blocked) => break,
            Err(ReadError::Reset(code)) => {
              state.reset = Some(code.into_inner());
              break;
            }
          }
        },
        Err(_) => state.fin = true,
      }
      quic.read(state.recv_len - before);
      if state.fin || state.reset.is_some() {
        self.reading = false;
        state.wake_reader();
      }
    }
    quic.note_behind(&mut self.behind, self.reading && state.recv_blocked);
    // Writes until QUIC says Blocked: only that registers the stream for Writable.
    while self.writing && state.stopped.is_none() && !state.send.is_empty() {
      match quic.write(id, state.sending()) {
        Ok(written) if written.bytes > 0 => state.sent(written.chunks, written.bytes),
        Ok(_) | Err(WriteError::Blocked) => break,
        Err(WriteError::Stopped(code)) => state.stopped = Some(code.into_inner()),
        Err(WriteError::ClosedStream) => state.stopped = Some(0),
      }
    }
    if self.writing && state.stopped.is_some() {
      state.wake_writer();
      self.writing = false;
    }
    if self.writing && state.send.is_empty() && (state.finish || state.writer_gone) {
      let _ = quic.send_stream(id).finish();
      self.writing = false;
    }
    !self.reading && !self.writing
  }

  /// The peer sent `STOP_SENDING`.
  pub(crate) fn stopped(&mut self, code: VarInt) {
    let mut state = self.shared.lock();
    state.stopped = Some(code.into_inner());
    state.wake_writer();
    self.writing = false;
  }

  /// The connection is gone.
  pub(crate) fn close(&mut self) {
    self.shared.lock().close();
  }
}
