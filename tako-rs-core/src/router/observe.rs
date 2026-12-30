//! Completed requests, reported without the strings and the full pipeline signals need.

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use arc_swap::ArcSwap;
use http::Method;
use http::StatusCode;

use super::Mode;
use super::Router;
use super::dispatch::is_bodiless;
use crate::body::BodyEnd;
use crate::body::TakoBody;
use crate::server_support::guard;
use crate::types::Response;

/// How a request ended for its router.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
  /// Its answer is ready.
  Answered(StatusCode),
  /// Its handler or a middleware panicked, which a server answers with `500`.
  Panicked,
  /// The server dropped it before the answer was ready, as when its client leaves.
  Abandoned,
}

impl Outcome {
  /// The status the client gets; `None` for an abandoned request.
  pub fn status(self) -> Option<StatusCode> {
    match self {
      Self::Answered(status) => Some(status),
      Self::Panicked => Some(StatusCode::INTERNAL_SERVER_ERROR),
      Self::Abandoned => None,
    }
  }
}

/// A request that its router is done with, as [`Router::observe`] reports it.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Completed<'a> {
  pub method: &'a Method,
  /// The path the matched route was registered with; `None` when no route matched.
  pub route: Option<&'a str>,
  pub outcome: Outcome,
  /// The time since the request was routed; its response body may still be on the way.
  pub elapsed: Duration,
  /// The size of the response body, or `None` for a stream, which [`Router::observe_streams`]
  /// reports once it has ended.
  pub body: Option<u64>,
}

/// A streamed response body that has ended, as [`Router::observe_streams`] reports it.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct EndedStream<'a> {
  pub method: &'a Method,
  /// The path the matched route was registered with; `None` when no route matched.
  pub route: Option<&'a str>,
  pub status: StatusCode,
  pub end: BodyEnd,
  /// The time since the request was routed.
  pub elapsed: Duration,
}

type Observer = Arc<dyn Fn(&Completed<'_>) + Send + Sync>;
type StartObserver = Arc<dyn Fn(&Method, Option<&str>) + Send + Sync>;
type StreamObserver = Arc<dyn Fn(&EndedStream<'_>) + Send + Sync>;

#[derive(Default)]
pub(crate) struct Observers {
  starts: ArcSwap<Vec<StartObserver>>,
  ends: ArcSwap<Vec<Observer>>,
  streams: ArcSwap<Vec<StreamObserver>>,
  any: AtomicBool,
}

impl Observers {
  #[inline]
  pub(crate) fn any(&self) -> bool {
    self.any.load(Ordering::Acquire)
  }

  fn add<T: ?Sized>(&self, list: &ArcSwap<Vec<Arc<T>>>, observer: &Arc<T>) {
    list.rcu(|current| {
      let mut next = (**current).clone();
      if !next.iter().any(|known| Arc::ptr_eq(known, observer)) {
        next.push(Arc::clone(observer));
      }
      next
    });
    self.any.store(true, Ordering::Release);
  }

  /// Adds the observers of a nested router, which see every request of this one.
  pub(super) fn merge_from(&self, child: &Self) {
    for observer in child.starts.load().iter() {
      self.add(&self.starts, observer);
    }
    for observer in child.ends.load().iter() {
      self.add(&self.ends, observer);
    }
    for observer in child.streams.load().iter() {
      self.add(&self.streams, observer);
    }
  }
}

impl<M: Mode> Router<M> {
  /// Calls `observer` once with each request the router is done with: answered, timed out,
  /// panicked or abandoned. It runs on the request's worker and must not block.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::router::Router;
  ///
  /// let router = Router::new();
  /// router.observe(|done| {
  ///     println!("{} {:?} {:?} {:?}", done.method, done.route, done.outcome, done.elapsed);
  /// });
  /// ```
  pub fn observe<F>(&self, observer: F) -> &Self
  where
    F: Fn(&Completed<'_>) + Send + Sync + 'static,
  {
    let observers = &self.observers;
    observers.add(&observers.ends, &(Arc::new(observer) as Observer));
    self
  }

  /// Calls `observer` with the method and the route, if one matched, of each request that starts;
  /// [`observe`](Self::observe) reports the same request once it has ended.
  pub fn observe_start<F>(&self, observer: F) -> &Self
  where
    F: Fn(&Method, Option<&str>) + Send + Sync + 'static,
  {
    let observers = &self.observers;
    observers.add(&observers.starts, &(Arc::new(observer) as StartObserver));
    self
  }

  /// Calls `observer` once with each response body that was a stream, when it has ended: sent,
  /// failed, or cut because its client left. Of other bodies, [`observe`](Self::observe) has the
  /// size. It runs on the request's worker and must not block.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::router::Router;
  ///
  /// let router = Router::new();
  /// router.observe_streams(|stream| {
  ///     println!("{:?} {:?} {:?}", stream.route, stream.end, stream.elapsed);
  /// });
  /// ```
  pub fn observe_streams<F>(&self, observer: F) -> &Self
  where
    F: Fn(&EndedStream<'_>) + Send + Sync + 'static,
  {
    let observers = &self.observers;
    observers.add(&observers.streams, &(Arc::new(observer) as StreamObserver));
    self
  }

  /// Reports the start of a request, whose end the [`Observed`] reports.
  pub(super) fn start_observed<'a>(
    &'a self,
    method: &'a Method,
    route: Option<&'a str>,
  ) -> Observed<'a> {
    for observer in self.observers.starts.load().iter() {
      observer(method, route);
    }
    self.resume_observed(method, route, Instant::now())
  }

  pub(super) fn resume_observed<'a>(
    &'a self,
    method: &'a Method,
    route: Option<&'a str>,
    started: Instant,
  ) -> Observed<'a> {
    Observed {
      observers: &self.observers,
      method,
      route,
      started,
    }
  }
}

/// An observed request; dropping it reports a panic or that the request was abandoned.
pub(super) struct Observed<'a> {
  observers: &'a Observers,
  method: &'a Method,
  route: Option<&'a str>,
  started: Instant,
}

impl Observed<'_> {
  /// Reports the answer, whose body, if it is a stream, will report its end.
  pub(super) fn answered(self, response: &mut Response) {
    // Not dropped, so that an observer that panics here does not get a second report.
    let this = ManuallyDrop::new(self);
    let status = response.status();
    let size = if is_bodiless(this.method, status) {
      Some(0)
    } else {
      response.body().buffered_len()
    };
    this.report(Outcome::Answered(status), size);
    if size.is_none() {
      this.watch(response.body_mut(), status);
    }
  }

  #[cold]
  fn watch(&self, body: &mut TakoBody, status: StatusCode) {
    let streams = self.observers.streams.load_full();
    if streams.is_empty() {
      return;
    }
    let (method, started) = (self.method.clone(), self.started);
    let route = self.route.map(Box::<str>::from);
    *body = std::mem::take(body).on_end(move |end| {
      let ended = EndedStream {
        method: &method,
        route: route.as_deref(),
        status,
        end,
        elapsed: started.elapsed(),
      };
      streams.iter().for_each(|observer| observer(&ended));
    });
  }

  /// Leaves the report to a later [`Router::resume_observed`].
  pub(super) fn pause(self) -> Instant {
    ManuallyDrop::new(self).started
  }

  fn report(&self, outcome: Outcome, body: Option<u64>) {
    let completed = Completed {
      method: self.method,
      route: self.route,
      outcome,
      elapsed: self.started.elapsed(),
      body,
    };
    for observer in self.observers.ends.load().iter() {
      observer(&completed);
    }
  }
}

impl Drop for Observed<'_> {
  fn drop(&mut self) {
    let outcome = if std::thread::panicking() {
      Outcome::Panicked
    } else {
      Outcome::Abandoned
    };
    // A second panic while the first one unwinds would end the process.
    let _ = guard::catch("a request observer", || self.report(outcome, Some(0)));
  }
}
