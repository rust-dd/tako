use std::time::Duration;

const FIRST: Duration = Duration::from_millis(5);
const LONGEST: Duration = Duration::from_secs(1);

/// The pause after an accept or UDP receive error such as `EMFILE` or `ENOBUFS`, which leaves the
/// socket open: 5 ms, doubled up to 1 s while errors come in a row.
pub(crate) struct Backoff(Duration);

impl Backoff {
  pub(crate) const fn new() -> Self {
    Self(FIRST)
  }

  pub(crate) fn reset(&mut self) {
    self.0 = FIRST;
  }

  /// The pause that is due, for a loop with a timer of its own; the next one is longer.
  pub(crate) fn grow(&mut self) -> Duration {
    let due = self.0;
    self.0 = (due * 2).min(LONGEST);
    due
  }

  /// Sleeps for the pause that is due.
  pub(crate) async fn sleep(&mut self) {
    tako_rs_core::rt::sleep(self.grow()).await;
  }
}
