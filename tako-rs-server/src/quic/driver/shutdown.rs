//! The end of a driver: connections get the application's grace period for their work.

use std::future::Future;
use std::time::Duration;
use std::time::Instant;

use tako_rs_core::router::Locality;

use super::App;
use super::Conn;
use super::Driver;
use super::Socket;
use super::mark;
use crate::server::supervisor::Drain;

/// The time before the deadline at which the last connections close, so that their peers hear of
/// it: at the deadline, the server may drop the driver.
const FAREWELL: Duration = Duration::from_millis(100);

pub(super) struct Shutdown {
  /// Connections may finish their work until then.
  pub(super) grace: Option<Instant>,
  pub(super) drain: Instant,
}

impl<A: App, S: Socket, St: Future<Output = Instant>, L: Locality> Driver<A, S, St, L> {
  pub(super) fn begin_shutdown(&mut self, now: Instant, deadline: Instant) {
    tracing::debug!("Shutdown signal received, stopping {}...", A::NAME);
    let left = deadline.saturating_duration_since(now);
    let left = left.saturating_sub(FAREWELL.min(left / 4));
    self.shutdown = Some(Shutdown {
      grace: Some(now + left.min(self.settings.grace)),
      drain: deadline,
    });
    self.app.stop();
    for (key, slot) in self.conns.iter_mut().enumerate() {
      if let Some(slot) = slot {
        slot.conn.go_away(now);
        mark(&mut self.dirty, key, slot);
      }
    }
  }

  /// While shutting down, closes connections whose work finished, and all of them once the grace
  /// period ends.
  pub(super) fn drain_step(&mut self, now: Instant) {
    let Some(shutdown) = &mut self.shutdown else {
      return;
    };
    let expired = shutdown.grace.is_some_and(|grace| now >= grace);
    if expired {
      shutdown.grace = None;
    }
    for (key, slot) in self.conns.iter_mut().enumerate() {
      let Some(slot) = slot else {
        continue;
      };
      if expired && !slot.conn.quic().is_closed() && slot.conn.is_busy() {
        self.drained = Drain::Cut;
      }
      if slot.conn.drain(expired, now) {
        mark(&mut self.dirty, key, slot);
      }
    }
  }

  pub(in crate::quic) fn drained(&self) -> Drain {
    self.drained
  }

  /// When shutdown must be done by, for work that follows the driver.
  pub(in crate::quic) fn drain_deadline(&self) -> Option<Instant> {
    self.shutdown.as_ref().map(|s| s.drain)
  }
}
