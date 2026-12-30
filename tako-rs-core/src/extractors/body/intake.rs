use std::task::Context;
use std::time::Duration;
use std::time::Instant;

use http::Extensions;

use super::BodyReadError;
use crate::budget::Lease;
use crate::budget::MemoryBudget;
use crate::budget::Refusal;
use crate::rt;

/// The slowest a client may send a body or message that is buffered, so that stalled clients
/// cannot keep the [memory budget](crate::budget) to themselves. A slower body gets a 408, and
/// a slower WebSocket message closes its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BodyPace {
  /// How long a body may take however little arrives, 30 s by default.
  pub grace: Duration,
  /// The rate past `grace`, as an average over the whole body: 500 bytes a second by default,
  /// and 0 makes `grace` the time limit of the body.
  pub bytes_per_second: u32,
}

impl Default for BodyPace {
  fn default() -> Self {
    Self {
      grace: Duration::from_secs(30),
      bytes_per_second: 500,
    }
  }
}

impl BodyPace {
  /// Any pace will do.
  pub const UNLIMITED: Self = Self {
    grace: Duration::MAX,
    bytes_per_second: 0,
  };

  #[must_use]
  pub const fn new(grace: Duration, bytes_per_second: u32) -> Self {
    Self {
      grace,
      bytes_per_second,
    }
  }

  /// When a body that began at `started` and has `received` bytes is too slow.
  fn deadline(self, started: Instant, received: u64) -> Option<Instant> {
    let earned = received
      .saturating_mul(1000)
      .checked_div(u64::from(self.bytes_per_second))
      .unwrap_or_default();
    started.checked_add(self.grace.checked_add(Duration::from_millis(earned))?)
  }
}

/// The budget and pace of one request's bodies and messages.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct Terms {
  budget: Option<MemoryBudget>,
  pace: BodyPace,
}

impl Terms {
  pub fn of(extensions: &Extensions) -> Self {
    Self {
      budget: extensions.get::<MemoryBudget>().cloned(),
      pace: extensions.get::<BodyPace>().copied().unwrap_or_default(),
    }
  }

  /// The same budget at any pace.
  #[cfg(feature = "grpc")]
  pub(crate) fn unpaced(self) -> Self {
    Self {
      pace: BodyPace::UNLIMITED,
      ..self
    }
  }
}

/// Watches the client while something of it is being buffered: what the bytes so far hold of
/// the memory budget, and how fast they arrive.
#[doc(hidden)]
pub struct Intake {
  lease: Lease,
  pace: BodyPace,
  received: u64,
  waiting: Option<(Instant, Option<rt::Sleep>)>,
}

impl Intake {
  pub fn new(terms: Terms) -> Self {
    Self {
      lease: Lease::new(terms.budget),
      pace: terms.pace,
      received: 0,
      waiting: None,
    }
  }

  pub fn receive(&mut self, bytes: usize) {
    self.received += bytes as u64;
  }

  /// Called each time the client has nothing more yet, with the memory held meanwhile. Bytes
  /// that never wait for the client are not counted, so a body that arrives at once costs nothing.
  pub fn wait(&mut self, cx: &mut Context<'_>, held: usize) -> Result<(), BodyReadError> {
    self.lease.hold(held)?;
    let (started, timer) = self.waiting.get_or_insert_with(|| (rt::now(), None));
    loop {
      let Some(deadline) = self.pace.deadline(*started, self.received) else {
        return Ok(());
      };
      let timer = timer.get_or_insert_with(|| rt::sleep_until(deadline));
      if timer.poll_deadline(cx).is_pending() {
        return Ok(());
      }
      // The timer runs from the bytes of the wait that set it; more may have arrived since.
      if deadline <= rt::now() {
        return Err(BodyReadError::TooSlow);
      }
      timer.reset(deadline);
    }
  }
}

impl From<Refusal> for BodyReadError {
  fn from(refusal: Refusal) -> Self {
    match refusal {
      Refusal::Busy => Self::Overloaded,
      Refusal::TooLarge => Self::TooLarge,
    }
  }
}
