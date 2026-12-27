//! Completed requests, reported without the strings and the full pipeline signals need.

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

/// A request whose response is ready, as [`Router::observe`] reports it.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Completed<'a> {
  pub method: &'a Method,
  /// The path the matched route was registered with; `None` when no route matched.
  pub route: Option<&'a str>,
  pub status: StatusCode,
  /// The time since the request was routed; its response body may still be on the way.
  pub elapsed: Duration,
}

type Observer = Arc<dyn Fn(&Completed<'_>) + Send + Sync>;

#[derive(Default)]
pub(crate) struct Observers {
  list: ArcSwap<Vec<Observer>>,
  any: AtomicBool,
}

impl Observers {
  #[inline]
  pub(crate) fn any(&self) -> bool {
    self.any.load(Ordering::Acquire)
  }

  fn add(&self, observer: &Observer) {
    self.list.rcu(|current| {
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
    for observer in child.list.load().iter() {
      self.add(observer);
    }
  }
}

impl<M: Mode> Router<M> {
  /// Calls `observer` with each request once its answer is ready, timed-out ones included; it
  /// runs on the request's worker and must not block.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::router::Router;
  ///
  /// let router = Router::new();
  /// router.observe(|done| {
  ///     println!("{} {:?} {} {:?}", done.method, done.route, done.status, done.elapsed);
  /// });
  /// ```
  pub fn observe<F>(&self, observer: F) -> &Self
  where
    F: Fn(&Completed<'_>) + Send + Sync + 'static,
  {
    self.observers.add(&(Arc::new(observer) as Observer));
    self
  }

  pub(super) fn report(
    &self,
    method: &Method,
    route: Option<&str>,
    status: StatusCode,
    started: Instant,
  ) {
    let completed = Completed {
      method,
      route,
      status,
      elapsed: started.elapsed(),
    };
    for observer in self.observers.list.load().iter() {
      observer(&completed);
    }
  }
}
