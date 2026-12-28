use std::time::Instant;

use http::Method;
use http::StatusCode;
use http::Uri;

use crate::route::Route;
use crate::router::Mode;
use crate::signals::Event;
use crate::signals::Signal;
use crate::signals::SignalArbiter;
use crate::signals::app_signals;
use crate::types::Request;

pub(super) struct RequestSignals<'a> {
  router: &'a SignalArbiter,
  route: Option<(&'a str, &'a SignalArbiter)>,
  method: Method,
  uri: Uri,
  started: Instant,
}

/// Whether any app, router, or route listener wants request signals.
pub(super) fn listening<M: Mode>(router: &SignalArbiter, route: Option<&Route<M>>) -> bool {
  app_signals().hears_requests()
    || router.hears_requests()
    || route.is_some_and(|route| route.signals.hears_requests())
}

impl<'a> RequestSignals<'a> {
  pub fn new<M: Mode>(
    router: &'a SignalArbiter,
    route: Option<&'a Route<M>>,
    req: &Request,
  ) -> Option<Self> {
    if !listening(router, route) {
      return None;
    }
    Some(Self {
      router,
      route: route.map(|route| (&*route.path, &route.signals)),
      method: req.method().clone(),
      uri: req.uri().clone(),
      started: Instant::now(),
    })
  }

  pub async fn started(&self) {
    self.emit(Event::RequestStarted, None, None).await;
    if let Some((_, arbiter)) = self.route {
      let event = Event::RouteRequestStarted;
      self.emit(event, None, Some(arbiter)).await;
    }
  }

  pub async fn complete(self, status: StatusCode) {
    if let Some((_, arbiter)) = self.route {
      let event = Event::RouteRequestCompleted;
      self.emit(event, Some(status), Some(arbiter)).await;
    }
    self.emit(Event::RequestCompleted, Some(status), None).await;
  }

  /// Emits `event` on `route`, the router and the app, as far as something listens to it there.
  async fn emit(&self, event: Event, status: Option<StatusCode>, route: Option<&SignalArbiter>) {
    let arbiters = [route, Some(self.router), Some(app_signals())];
    if !(arbiters.iter().flatten()).any(|arbiter| arbiter.hears(event)) {
      return;
    }
    let mut signal = Signal::with_capacity(event.id(), 5)
      .meta("method", self.method.as_str())
      .meta("path", self.uri.path())
      .meta("route", self.route.map_or("unmatched", |(path, _)| path));
    if let Some(status) = status {
      signal = signal.meta("status", status.as_str()).meta(
        "duration_us",
        self.started.elapsed().as_micros().to_string(),
      );
    }
    for arbiter in arbiters.into_iter().flatten() {
      if arbiter.hears(event) {
        arbiter.emit(signal.clone()).await;
      }
    }
  }
}
