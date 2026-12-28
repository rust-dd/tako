use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::time::Duration;

use crate::rt::Sleep;

/// How long a client that closed its side is still answered: a half-closed one reads on, but
/// one that left looks the same until a write to it fails.
pub(super) struct HalfClose {
  timeout: Option<Duration>,
  timer: Option<Sleep>,
}

impl HalfClose {
  pub(super) fn new(timeout: Option<Duration>) -> Self {
    Self {
      timeout,
      timer: None,
    }
  }

  /// Whether the time is up; it starts with the first call after a [`restart`](Self::restart).
  pub(super) fn expired(&mut self, cx: &mut Context<'_>) -> bool {
    let Some(timeout) = self.timeout else {
      return false;
    };
    let timer = self.timer.get_or_insert_with(|| crate::rt::sleep(timeout));
    Pin::new(timer).poll(cx).is_ready()
  }

  /// Response bytes went out.
  pub(super) fn restart(&mut self) {
    self.timer = None;
  }
}
