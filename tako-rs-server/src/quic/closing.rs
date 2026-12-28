//! `quinn-proto` 0.11.19 never sends the close of a connection whose congestion window is full: a
//! closed connection takes no more acknowledgements (quinn-rs/quinn#2785).

use std::any::Any;
use std::cell::Cell;
use std::sync::Arc;
use std::time::Instant;

use quinn_proto::RttEstimator;
use quinn_proto::congestion::Controller;
use quinn_proto::congestion::ControllerFactory;
use quinn_proto::congestion::ControllerMetrics;

thread_local! {
  static CLOSING: Cell<bool> = const { Cell::new(false) };
}

/// Runs `transmit` of a closed connection as if its congestion window had room.
pub(super) fn with_room<T>(transmit: impl FnOnce() -> T) -> T {
  struct Reset;
  impl Drop for Reset {
    fn drop(&mut self) {
      CLOSING.set(false);
    }
  }
  CLOSING.set(true);
  let _reset = Reset;
  transmit()
}

/// A congestion controller that [`with_room`] can open.
pub(super) struct Openable<T>(pub(super) T);

impl<F: ControllerFactory + Clone> ControllerFactory for Openable<F> {
  fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
    let inner = Arc::new(self.0.clone()).build(now, current_mtu);
    Box::new(Openable(inner))
  }
}

impl Controller for Openable<Box<dyn Controller>> {
  fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
    self.0.on_sent(now, bytes, last_packet_number);
  }

  fn on_ack(
    &mut self,
    now: Instant,
    sent: Instant,
    bytes: u64,
    app_limited: bool,
    rtt: &RttEstimator,
  ) {
    self.0.on_ack(now, sent, bytes, app_limited, rtt);
  }

  fn on_end_acks(
    &mut self,
    now: Instant,
    in_flight: u64,
    app_limited: bool,
    largest_packet_num_acked: Option<u64>,
  ) {
    self
      .0
      .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
  }

  fn on_congestion_event(
    &mut self,
    now: Instant,
    sent: Instant,
    is_persistent_congestion: bool,
    lost_bytes: u64,
  ) {
    self
      .0
      .on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
  }

  fn on_mtu_update(&mut self, new_mtu: u16) {
    self.0.on_mtu_update(new_mtu);
  }

  fn window(&self) -> u64 {
    if CLOSING.get() {
      // Past `u32::MAX` nothing is paced either.
      u64::MAX
    } else {
      self.0.window()
    }
  }

  fn metrics(&self) -> ControllerMetrics {
    self.0.metrics()
  }

  fn clone_box(&self) -> Box<dyn Controller> {
    Box::new(Self(self.0.clone_box()))
  }

  fn initial_window(&self) -> u64 {
    self.0.initial_window()
  }

  fn into_any(self: Box<Self>) -> Box<dyn Any> {
    self
  }
}
