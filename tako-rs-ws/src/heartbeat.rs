//! Pings a silent peer and gives it up when it stays silent.

use std::task::Context;
use std::task::Poll;
use std::task::ready;
use std::time::Duration;
use std::time::Instant;

use tako_rs_core::router::Locality;
use tako_rs_io::rt;

use super::runtime::Sleep;
use super::runtime::sleep;
use super::socket::Core;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
  /// The peer sent nothing for a period, and nothing for another one after a ping.
  Silent,
  /// The handler has read the end of the connection, so there is no peer left to watch.
  Read,
}

pub(super) struct Heartbeat {
  period: Duration,
  timer: Sleep,
  pinged: Option<Instant>,
}

impl Heartbeat {
  pub(super) fn new(period: Duration) -> Self {
    Self {
      period,
      timer: sleep(period),
      pinged: None,
    }
  }

  pub(super) fn poll<L: Locality>(
    &mut self,
    shared: &L::Cell<Core>,
    cx: &mut Context<'_>,
  ) -> Poll<End> {
    loop {
      ready!(self.timer.poll_deadline(cx));
      let now = rt::now();
      let mut core = L::lock(shared);
      let Some(heard) = core.heard(now, self.period, cx) else {
        return Poll::Ready(End::Read);
      };
      let last = self.pinged.map_or(heard, |pinged| pinged.max(heard));
      let quiet = now.saturating_duration_since(last);
      let wait = match self.period.checked_sub(quiet) {
        Some(left) if !left.is_zero() => left,
        _ if self.pinged.is_some_and(|pinged| pinged >= heard) => {
          return Poll::Ready(End::Silent);
        }
        _ => {
          core.ping(cx);
          self.pinged = Some(now);
          self.period
        }
      };
      self.timer.reset(now + wait);
    }
  }
}
