//! A connection's unidirectional streams: our control stream, and the peer's control, QPACK
//! and WebTransport streams.

use std::time::Duration;
use std::time::Instant;

use bytes::BytesMut;
use quinn_proto::Dir;
use quinn_proto::ReadError;
use quinn_proto::StreamId;
use tako_rs_core::router::Mode;
use tako_rs_proto::h3::Code;
use tako_rs_proto::h3::conn::Connection as Engine;
use tako_rs_proto::h3::conn::Error;
use tako_rs_proto::h3::conn::UniEvent;
use tako_rs_proto::h3::conn::UniKind;

use super::conn::Conn;
use super::conn::Ctx;
use super::varint;

/// A client gets three round trips and this much to hear of a shutdown, so that one lost packet
/// does not matter, but no more than `MAX_HEARING`.
const HEARING: Duration = Duration::from_millis(25);
const MAX_HEARING: Duration = Duration::from_secs(1);

impl<M: Mode> Conn<M> {
  pub(super) fn read_uni(&mut self, id: StreamId, ctx: &mut Ctx<'_, '_, M>) -> Result<(), Code> {
    let Some(uni) = self.uni.get_mut(&id) else {
      return Ok(());
    };
    let quic = &mut self.core.quic;
    let h3 = &mut self.core.h3;
    let mut ended = false;
    let mut stop = None;
    let mut failure = None;
    #[cfg(feature = "webtransport")]
    let mut handoff = None;
    match quic.recv_stream(id).read(true) {
      Ok(mut chunks) => loop {
        match chunks.next(usize::MAX) {
          Ok(Some(chunk)) => {
            let mut input = chunk.bytes;
            loop {
              match uni.recv(h3, &mut input) {
                Ok(Some(UniEvent::Opened(UniKind::Unknown(_)))) => {
                  stop = Some(Code::H3_STREAM_CREATION_ERROR);
                }
                #[cfg(feature = "webtransport")]
                Ok(Some(UniEvent::Opened(UniKind::WebTransport { session_id }))) => {
                  let rest = std::mem::take(&mut input);
                  handoff = Some(super::wt::Handoff { session_id, rest });
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => {
                  failure = Some(error);
                  break;
                }
              }
            }
            #[cfg(feature = "webtransport")]
            if handoff.is_some() {
              break;
            }
            if stop.is_some() || failure.is_some() {
              break;
            }
          }
          Ok(None) | Err(ReadError::Reset(_)) => {
            ended = true;
            break;
          }
          Err(ReadError::Blocked) => break,
        }
      },
      Err(_) => ended = true,
    }
    match failure {
      Some(Error::Connection(code)) => return Err(code),
      Some(Error::Stream(code)) => stop = Some(code),
      Some(Error::HeadTooLarge) => stop = Some(Code::H3_EXCESSIVE_LOAD),
      None => {}
    }
    #[cfg(feature = "webtransport")]
    if let Some(handoff) = handoff {
      self.uni.remove(&id);
      self.hand_off(id, handoff, ctx);
      return Ok(());
    }
    #[cfg(not(feature = "webtransport"))]
    let _ = ctx;
    if let Some(code) = stop {
      let _ = quic.recv_stream(id).stop(varint(code));
      self.uni.remove(&id);
    } else if ended {
      let result = uni.finish(h3);
      self.uni.remove(&id);
      if let Err(Error::Connection(code)) = result {
        return Err(code);
      }
    }
    Ok(())
  }

  pub(super) fn open_control(&mut self) {
    if self.control.is_some() {
      return;
    }
    let Some(id) = self.core.quic.streams().open(Dir::Uni) else {
      return;
    };
    self.control = Some(id);
    self.core.quic.set_control(id);
    let mut out = BytesMut::new();
    self.core.h3.open_control(&mut out);
    self.control_out.push(out.freeze());
    self.flush_control();
  }

  pub(super) fn flush_control(&mut self) {
    let Some(id) = self.control else {
      return;
    };
    // Writes until QUIC says Blocked: only that registers the stream for Writable.
    while !self.control_out.is_empty()
      && let Ok(written) = self.core.quic.write(id, &mut self.control_out)
      && written.bytes > 0
    {
      self.control_out.drain(..written.chunks);
      self.core.quic.control_written();
    }
  }

  /// Starts a graceful close: the client gets time to hear of it, and what it had sent by then
  /// is served. A WebTransport session ends.
  pub(super) fn announce_goaway(&mut self, now: Instant) {
    if self.closed {
      return;
    }
    if self.control.is_none() {
      self.close(Code::H3_NO_ERROR, now);
      return;
    }
    let wait = self.core.quic.rtt() * 3 + HEARING;
    self.leaving = Some(now + wait.min(MAX_HEARING));
    self.send_goaway(Engine::announce_goaway);
  }

  /// The client had its time: requests it still opens are rejected.
  pub(super) fn finish_goaway(&mut self) {
    self.send_goaway(Engine::goaway);
  }

  fn send_goaway(&mut self, encode: fn(&mut Engine, &mut BytesMut)) {
    #[cfg(feature = "webtransport")]
    self.end_session();
    let mut out = BytesMut::new();
    encode(&mut self.core.h3, &mut out);
    if !out.is_empty() {
      self.control_out.push(out.freeze());
      self.flush_control();
    }
  }
}
