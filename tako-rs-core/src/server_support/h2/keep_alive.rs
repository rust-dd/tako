//! PINGs that tell whether an HTTP/2 client is still there.

use std::task::Context;
use std::time::Duration;

use tako_rs_proto::h2::conn::Connection;

use crate::server_support::wire::Tick;

/// Silent ticks that end a connection whose socket is full. The PING waits behind the response
/// there, and a slow client makes room in steps that can take longer than one interval.
const FULL_SOCKET_TICKS: u8 = 3;

pub(super) struct KeepAlive {
  tick: Tick,
  /// The client sent bytes, or took some from a full socket, since the last tick.
  heard: bool,
  /// Ticks in a row that found the PING unanswered and nothing heard.
  silent: u8,
}

impl KeepAlive {
  pub(super) fn new(interval: Duration) -> Self {
    Self {
      tick: Tick::new(interval),
      heard: false,
      silent: 0,
    }
  }

  pub(super) fn poll(&mut self, engine: &mut Connection, cx: &Context<'_>) {
    while self.tick.fired(cx) {
      let heard = std::mem::take(&mut self.heard);
      if engine.ping() || heard {
        self.silent = 0;
      } else {
        self.silent += 1;
      }
    }
  }

  pub(super) fn heard(&mut self) {
    self.heard = true;
    self.silent = 0;
  }

  /// Whether the client is gone. Ask after a read and a write: when a handler kept the worker
  /// busy over the tick, the answer may still be in the socket.
  pub(super) fn is_lost(&self, socket_full: bool) -> bool {
    self.silent >= if socket_full { FULL_SOCKET_TICKS } else { 1 }
  }
}
