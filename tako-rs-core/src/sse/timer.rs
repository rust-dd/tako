use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use crate::rt;
use crate::rt::Sleep;
use crate::rt::later;

/// Arms on first poll because Compio timers belong to the thread driving the response.
pub(super) struct KeepAliveTimer {
  deadline: Instant,
  sleep: Option<Sleep>,
}

impl KeepAliveTimer {
  pub(super) fn new(period: Duration) -> Self {
    Self {
      deadline: later(rt::now(), period),
      sleep: None,
    }
  }

  pub(super) fn reset(&mut self, period: Duration) {
    self.deadline = later(rt::now(), period);
    if let Some(sleep) = self.sleep.as_mut() {
      sleep.reset(self.deadline);
    }
  }

  pub(super) fn poll_elapsed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
    let deadline = self.deadline;
    let sleep = self.sleep.get_or_insert_with(|| rt::sleep_until(deadline));
    sleep.poll_deadline(cx)
  }
}
