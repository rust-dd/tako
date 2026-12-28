//! The events tako emits by itself; each is built only for an arbiter that has a listener for it.

use std::sync::atomic::AtomicU16;
use std::sync::atomic::Ordering;

use super::signal::ids;
use crate::queue::signal_ids;

#[derive(Clone, Copy)]
pub(crate) enum Event {
  ConnectionOpened,
  ConnectionClosed,
  RequestStarted,
  RequestCompleted,
  RouteRequestStarted,
  RouteRequestCompleted,
  JobQueued,
  JobStarted,
  JobCompleted,
  JobFailed,
  JobRetrying,
  JobDeadLetter,
}

impl Event {
  const ALL: [Self; 12] = [
    Self::ConnectionOpened,
    Self::ConnectionClosed,
    Self::RequestStarted,
    Self::RequestCompleted,
    Self::RouteRequestStarted,
    Self::RouteRequestCompleted,
    Self::JobQueued,
    Self::JobStarted,
    Self::JobCompleted,
    Self::JobFailed,
    Self::JobRetrying,
    Self::JobDeadLetter,
  ];

  const REQUESTS: u16 = Self::RequestStarted.bit()
    | Self::RequestCompleted.bit()
    | Self::RouteRequestStarted.bit()
    | Self::RouteRequestCompleted.bit();

  pub(crate) const fn id(self) -> &'static str {
    match self {
      Self::ConnectionOpened => ids::CONNECTION_OPENED,
      Self::ConnectionClosed => ids::CONNECTION_CLOSED,
      Self::RequestStarted => ids::REQUEST_STARTED,
      Self::RequestCompleted => ids::REQUEST_COMPLETED,
      Self::RouteRequestStarted => ids::ROUTE_REQUEST_STARTED,
      Self::RouteRequestCompleted => ids::ROUTE_REQUEST_COMPLETED,
      Self::JobQueued => signal_ids::QUEUE_JOB_QUEUED,
      Self::JobStarted => signal_ids::QUEUE_JOB_STARTED,
      Self::JobCompleted => signal_ids::QUEUE_JOB_COMPLETED,
      Self::JobFailed => signal_ids::QUEUE_JOB_FAILED,
      Self::JobRetrying => signal_ids::QUEUE_JOB_RETRYING,
      Self::JobDeadLetter => signal_ids::QUEUE_JOB_DEAD_LETTER,
    }
  }

  const fn bit(self) -> u16 {
    1 << self as u16
  }
}

/// The events an arbiter ever had a listener for.
#[derive(Default)]
pub(super) struct Heard(AtomicU16);

impl Heard {
  /// Adds the events whose id `takes` accepts.
  pub(super) fn add(&self, takes: impl Fn(&str) -> bool) {
    let events = Event::ALL
      .into_iter()
      .filter(|event| takes(event.id()))
      .fold(0, |events, event| events | event.bit());
    self.0.fetch_or(events, Ordering::Release);
  }

  pub(super) fn merge(&self, other: &Self) {
    self
      .0
      .fetch_or(other.0.load(Ordering::Acquire), Ordering::Release);
  }

  #[inline]
  pub(super) fn has(&self, event: Event) -> bool {
    self.0.load(Ordering::Acquire) & event.bit() != 0
  }

  #[inline]
  pub(super) fn any_request(&self) -> bool {
    self.0.load(Ordering::Acquire) & Event::REQUESTS != 0
  }
}
