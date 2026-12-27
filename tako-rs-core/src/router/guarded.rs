//! A started request's timeout, error handlers and observers, without the full pipeline.

use std::future::Future;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Instant;

use http::Method;

use super::Mode;
use super::Router;
use super::dispatch::empty_status_response;
use super::observe::Observed;
use super::timeout::Limit;
use crate::middleware::Started;
use crate::route::Route;
use crate::types::Response;

/// How a [`Guarded`] request holds its router.
pub(crate) trait Held<M: Mode> {
  fn router(&self) -> &Router<M>;
}

impl<M: Mode> Held<M> for &Router<M> {
  fn router(&self) -> &Router<M> {
    self
  }
}

impl<M: Mode> Held<M> for Arc<Arc<Router<M>>> {
  fn router(&self) -> &Router<M> {
    self
  }
}

/// The route of a guarded request, and when it started while an observer waits for its end.
pub(crate) struct Guard<M: Mode> {
  route: NonNull<Route<M>>,
  /// The request is a HEAD, which a GET route answers too.
  head: bool,
  started: Option<Instant>,
}

// SAFETY: the pointer stands for a `&Route`, which is `Send` as routes are `Sync`.
unsafe impl<M: Mode> Send for Guard<M> where Route<M>: Sync {}

impl<M: Mode> Guard<M> {
  pub(super) fn new(route: &Route<M>, head: bool, started: Option<Instant>) -> Self {
    Self {
      route: NonNull::from(route),
      head,
      started,
    }
  }

  /// # Safety
  ///
  /// The guard must come from `router`.
  unsafe fn resume<'a>(&mut self, router: &'a Router<M>) -> (&'a Route<M>, Option<Observed<'a>>) {
    // SAFETY: the route is one of `router`'s, which cannot drop or change it while it is shared.
    let route = unsafe { self.route.as_ref() };
    let observed = self.started.take().map(|at| {
      let method = if self.head {
        &Method::HEAD
      } else {
        &route.method
      };
      router.resume_observed(method, Some(&route.path), at)
    });
    (route, observed)
  }
}

pin_project_lite::pin_project! {
  /// A started request, then what its router does with the response.
  pub(crate) struct Guarded<M: Mode, R: Held<M>> {
    #[pin]
    pending: Started<M>,
    router: R,
    guard: Guard<M>,
    limit: Limit,
  }

  impl<M: Mode, R: Held<M>> PinnedDrop for Guarded<M, R> {
    fn drop(this: Pin<&mut Self>) {
      let this = this.project();
      if this.guard.started.is_some() {
        // SAFETY: by `new`, the guard comes from this router.
        drop(unsafe { this.guard.resume(this.router.router()) });
      }
    }
  }
}

impl<M: Mode, R: Held<M>> Guarded<M, R> {
  /// # Safety
  ///
  /// `guard` must come from the router that `router` holds.
  pub(crate) unsafe fn new(pending: Started<M>, router: R, guard: Guard<M>) -> Self {
    Self {
      pending,
      router,
      guard,
      limit: Limit::default(),
    }
  }
}

impl<M: Mode, R: Held<M>> Future for Guarded<M, R> {
  type Output = Response;

  /// Out of line, so an unguarded answer polls as cheaply as the future it holds.
  #[inline(never)]
  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Response> {
    let mut this = self.project();
    let router = this.router.router();
    // SAFETY: by `new`, the guard comes from this router.
    let (route, observed) = unsafe { this.guard.resume(router) };
    let polled = if let Poll::Ready(response) = this.pending.as_mut().poll(cx) {
      Poll::Ready(response)
    } else if let (scope, Some(after)) = router.timeout_of(Some(route))
      && this.limit.poll(after, cx).is_ready()
    {
      // The handler is dropped before its replacement answer is made.
      this.pending.set(Started::never());
      Poll::Ready(empty_status_response(scope.timeout_status))
    } else {
      Poll::Pending
    };
    let Poll::Ready(response) = polled else {
      this.guard.started = observed.map(Observed::pause);
      return Poll::Pending;
    };
    let response = router.maybe_apply_error_handler(response);
    if let Some(observed) = observed {
      observed.answered(response.status());
    }
    Poll::Ready(response)
  }
}
