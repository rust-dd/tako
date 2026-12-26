use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use thread_local::ThreadLocal;

const CLOSED: u8 = 0;
const OPEN: u8 = 1;
const HALF_OPEN: u8 = 2;

/// When a breaker opens and for how long; times are in nanoseconds.
#[derive(Clone, Copy)]
pub(super) struct Limits {
  pub(super) min_requests: u64,
  pub(super) failure_ratio: f32,
  pub(super) cool_down: u64,
  pub(super) window: u64,
}

/// The breaker of one key; times are nanoseconds on its layer's clock.
pub(super) struct State {
  phase: AtomicU8,
  probing: AtomicBool,
  failures: AtomicU64,
  /// Per thread, since nearly every request adds one; only a failure needs the sum.
  successes: ThreadLocal<Count>,
  opened_at: AtomicU64,
  window_start: AtomicU64,
}

#[derive(Default)]
#[repr(align(64))]
struct Count(AtomicU64);

impl State {
  pub(super) fn new(now: u64) -> Self {
    Self {
      phase: AtomicU8::new(CLOSED),
      probing: AtomicBool::new(false),
      failures: AtomicU64::new(0),
      successes: ThreadLocal::new(),
      opened_at: AtomicU64::new(0),
      window_start: AtomicU64::new(now),
    }
  }

  /// Whether a request may pass, and if so whether as the probe.
  pub(super) fn admit(&self, limits: &Limits, now: impl FnOnce() -> u64) -> Option<bool> {
    let mut phase = self.phase.load(Ordering::Acquire);
    if phase == OPEN {
      let now = now();
      if now.saturating_sub(self.opened_at.load(Ordering::Relaxed)) < limits.cool_down {
        return None;
      }
      let half_open =
        (self.phase).compare_exchange(OPEN, HALF_OPEN, Ordering::AcqRel, Ordering::Acquire);
      phase = match half_open {
        Ok(_) => {
          self.restart_window(now);
          HALF_OPEN
        }
        Err(phase) => phase,
      };
    }
    if phase != HALF_OPEN {
      return Some(false);
    }
    if self.probing.swap(true, Ordering::AcqRel) {
      return None;
    }
    // The probe before this one may have settled the phase before it gave up its slot.
    let phase = self.phase.load(Ordering::Acquire);
    if phase == HALF_OPEN {
      return Some(true);
    }
    self.end_probe();
    (phase == CLOSED).then_some(false)
  }

  pub(super) fn settle(&self, limits: &Limits, now: u64, failed: bool, probe: bool) {
    let start = self.window_start.load(Ordering::Relaxed);
    if now.saturating_sub(start) >= limits.window
      && (self.window_start)
        .compare_exchange(start, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
      self.clear_counts();
    }
    match (failed, probe) {
      (false, false) => {
        (self.successes.get_or_default().0).fetch_add(1, Ordering::Relaxed);
      }
      (false, true) => {
        self.restart_window(now);
        self.phase.store(CLOSED, Ordering::Release);
      }
      (true, true) => self.open(now),
      (true, false) => {
        let failures = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        let successes = (self.successes.iter()).map(|count| count.0.load(Ordering::Relaxed));
        let total = failures + successes.sum::<u64>();
        if total >= limits.min_requests && failures as f32 / total as f32 >= limits.failure_ratio {
          self.open(now);
        }
      }
    }
  }

  pub(super) fn end_probe(&self) {
    self.probing.store(false, Ordering::Release);
  }

  fn open(&self, now: u64) {
    self.opened_at.store(now, Ordering::Relaxed);
    self.phase.store(OPEN, Ordering::Release);
  }

  fn restart_window(&self, now: u64) {
    self.window_start.store(now, Ordering::Relaxed);
    self.clear_counts();
  }

  fn clear_counts(&self) {
    self.failures.store(0, Ordering::Relaxed);
    for count in &self.successes {
      count.0.store(0, Ordering::Relaxed);
    }
  }
}
