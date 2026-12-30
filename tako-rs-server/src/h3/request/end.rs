//! How requests end early: the client leaves, does not end its request or takes nothing of the
//! response, or either side breaks off.

use std::time::Instant;

use quinn_proto::ReadError;
use quinn_proto::StreamId;
use tako_rs_core::router::Mode;
use tako_rs_proto::h3::Code;
use tako_rs_proto::h3::conn::Error;

use super::Core;
use super::Ctx;
use super::ENDING;
use super::Ending;
use super::Exchange;
use super::Out;
use super::UPLOAD_WINDOW;
use crate::h3::varint;

impl Exchange {
  /// Whether response bytes wait for the client to take some.
  pub(in crate::h3) fn is_held(&self) -> bool {
    self.out.as_ref().is_some_and(Out::is_held)
  }

  /// Counts half a send timeout, and resets the stream when the client took nothing for too long.
  pub(in crate::h3) fn count_stall<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId) {
    if self.out.as_mut().is_some_and(Out::count_stall) {
      self.reset(core, id, Code::H3_REQUEST_CANCELLED);
    }
  }

  /// Has the client end the request, which nobody reads anymore.
  pub(super) fn await_end<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId, now: Instant) {
    self.upload = None;
    if self.reading {
      let until = now + ENDING;
      self.ending = Some(Ending {
        until,
        room: UPLOAD_WINDOW,
      });
      core.ending.get_or_insert(until);
      self.skip(core, id);
    }
  }

  /// Drops what came of a request nobody reads.
  pub(super) fn skip<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId) {
    let Some(ending) = &mut self.ending else {
      return;
    };
    let mut skipped = 0;
    let mut open = true;
    if let Ok(mut chunks) = core.quic.recv_stream(id).read(true) {
      while open && skipped <= ending.room {
        match chunks.next(usize::MAX) {
          Ok(Some(chunk)) => skipped += chunk.bytes.len(),
          Err(ReadError::Blocked) => break,
          Ok(None) | Err(ReadError::Reset(_)) => open = false,
        }
      }
      let _ = chunks.finalize();
    } else {
      open = false;
    }
    core.quic.read(skipped);
    if !open {
      self.reading = false;
    } else if skipped > ending.room {
      self.stop_reading(core, id, Code::H3_NO_ERROR);
    } else {
      ending.room -= skipped;
    }
  }

  /// Stops a request whose client did not end it in time; else, when that will be.
  pub(in crate::h3) fn ending<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    now: Instant,
  ) -> Option<Instant> {
    let until = self.ending.as_ref().filter(|_| self.reading)?.until;
    if until > now {
      return Some(until);
    }
    self.stop_reading(core, id, Code::H3_NO_ERROR);
    None
  }

  /// The peer sent `STOP_SENDING`, which reset our side of the stream.
  pub(in crate::h3) fn stopped<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId) {
    self.abort();
    self.responded = true;
    self.stop_reading(core, id, Code::H3_REQUEST_CANCELLED);
  }

  /// The peer reset the request.
  pub(super) fn cancel<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId) {
    self.reading = false;
    self.abort();
    if !self.responded {
      self.responded = true;
      let _ = core
        .quic
        .send_stream(id)
        .reset(varint(Code::H3_REQUEST_CANCELLED));
    }
  }

  pub(super) fn fail<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    error: Error,
    ctx: &mut Ctx<'_, '_, M>,
  ) -> Result<(), Code> {
    match error {
      Error::Connection(code) => return Err(code),
      Error::Stream(code) => self.reset(core, id, code),
      Error::HeadTooLarge => {
        self.stop_reading(core, id, Code::H3_NO_ERROR);
        let out = Out::status(431, &mut ctx.scratch.buf, &mut ctx.scratch.date);
        self.drive(core, id, out, ctx);
      }
    }
    Ok(())
  }

  pub(super) fn reset<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId, code: Code) {
    self.abort();
    self.responded = true;
    let _ = core.quic.send_stream(id).reset(varint(code));
    self.stop_reading(core, id, code);
  }

  pub(super) fn stop_reading<M: Mode>(&mut self, core: &mut Core<M>, id: StreamId, code: Code) {
    self.upload = None;
    if std::mem::replace(&mut self.reading, false) {
      let _ = core.quic.recv_stream(id).stop(varint(code));
    }
  }
}
