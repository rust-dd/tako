use std::future::ready;
use std::sync::Arc;
use std::sync::Weak;

use anyhow::Result;
use http::Method;
use http::StatusCode;
use parking_lot::Mutex;
use tako_rs_core::body::BodyOutcome;
use tako_rs_core::plugins::TakoPlugin;
use tako_rs_core::router::Completed;
use tako_rs_core::router::EndedStream;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::signals::Registration;
use tako_rs_core::signals::Signal;
use tako_rs_core::signals::app_signals;
use tako_rs_core::signals::ids;

/// Turns completed requests and connection signals into metric updates; methods run on the
/// request's worker or the signal bus and must not block.
pub trait MetricsBackend: Send + Sync + 'static {
  /// Called when a request starts, with its route if one matched.
  fn on_request_started(&self, _method: &Method, _route: Option<&str>) {}

  /// Called once per request that started, however it ended.
  fn on_request_completed(&self, request: &Completed<'_>);

  /// Called when a response body that was a stream has ended; [`Completed::body`] was `None`.
  fn on_stream_ended(&self, _stream: &EndedStream<'_>) {}

  fn on_connection_opened(&self, signal: &Signal);

  fn on_connection_closed(&self, signal: &Signal);
}

/// Default Prometheus / `OTel` histogram bucket schedule (seconds), tuned for
/// HTTP request latencies between sub-millisecond and ten seconds.
pub const DEFAULT_LATENCY_BUCKETS_SEC: &[f64] = &[
  0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

pub struct MetricsPlugin<B: MetricsBackend> {
  backend: Arc<B>,
  /// Shared by the clones, so that every router they are on counts a connection once.
  connections: Arc<Mutex<Weak<Connections>>>,
}

impl<B: MetricsBackend> Clone for MetricsPlugin<B> {
  fn clone(&self) -> Self {
    Self {
      backend: Arc::clone(&self.backend),
      connections: Arc::clone(&self.connections),
    }
  }
}

impl<B: MetricsBackend> MetricsPlugin<B> {
  pub fn new(backend: B) -> Self {
    Self {
      backend: Arc::new(backend),
      connections: Arc::default(),
    }
  }

  fn connections(&self) -> Arc<Connections> {
    let mut shared = self.connections.lock();
    if let Some(connections) = shared.upgrade() {
      return connections;
    }
    let (opened, closed) = (self.backend.clone(), self.backend.clone());
    let connections = Arc::new(Connections([
      app_signals().on(ids::CONNECTION_OPENED, move |signal| {
        opened.on_connection_opened(&signal);
        ready(())
      }),
      app_signals().on(ids::CONNECTION_CLOSED, move |signal| {
        closed.on_connection_closed(&signal);
        ready(())
      }),
    ]));
    *shared = Arc::downgrade(&connections);
    connections
  }
}

/// The handlers of the application's connection signals, which go with the last router.
struct Connections([Registration; 2]);

impl Drop for Connections {
  fn drop(&mut self) {
    self.0.iter().for_each(Registration::remove);
  }
}

/// What a router with the plugin holds.
struct Observer<B> {
  backend: Arc<B>,
  _connections: Arc<Connections>,
}

impl<B: MetricsBackend> Observer<B> {
  fn started(&self, method: &Method, route: Option<&str>) {
    self.backend.on_request_started(method, route);
  }

  fn completed(&self, request: &Completed<'_>) {
    self.backend.on_request_completed(request);
  }

  fn stream_ended(&self, stream: &EndedStream<'_>) {
    self.backend.on_stream_ended(stream);
  }
}

impl<B: MetricsBackend, M: Mode> TakoPlugin<M> for MetricsPlugin<B> {
  fn name(&self) -> &'static str {
    "MetricsPlugin"
  }

  fn setup(&self, router: &Router<M>) -> Result<()> {
    let observer = Arc::new(Observer {
      backend: self.backend.clone(),
      _connections: self.connections(),
    });
    let (starts, streams) = (Arc::clone(&observer), Arc::clone(&observer));
    router.observe_start(move |method, route| starts.started(method, route));
    router.observe(move |request| observer.completed(request));
    router.observe_streams(move |stream| streams.stream_ended(stream));
    Ok(())
  }
}

/// A bounded `transport` label; a per-IP label would create one series per client.
pub(super) fn transport_label(signal: &Signal) -> &'static str {
  if signal.metadata.get("protocol").map(String::as_str) == Some("h3") {
    "h3"
  } else if signal.metadata.get("tls").map(String::as_str) == Some("true") {
    "tls"
  } else if signal.metadata.contains_key("unix_path") {
    "unix"
  } else {
    "tcp"
  }
}

/// The route template, or `unmatched`: raw paths would let scanners create unbounded series.
pub(super) fn route_label(route: Option<&str>) -> &str {
  route.unwrap_or("unmatched")
}

/// The status the client gets, or `aborted` for a request without an answer.
pub(super) fn status_label(status: Option<StatusCode>) -> String {
  status.map_or_else(|| "aborted".to_owned(), |status| status.as_str().to_owned())
}

/// The method, or `_OTHER` for one that is neither standard nor a route's: clients can make up
/// as many as they like.
pub(super) fn method_label<'a>(method: &'a Method, route: Option<&str>) -> &'a str {
  let standard = matches!(
    *method,
    Method::GET
      | Method::HEAD
      | Method::POST
      | Method::PUT
      | Method::DELETE
      | Method::CONNECT
      | Method::OPTIONS
      | Method::TRACE
      | Method::PATCH
  );
  if standard || route.is_some() {
    method.as_str()
  } else {
    "_OTHER"
  }
}

pub(super) fn outcome_label(outcome: BodyOutcome) -> &'static str {
  match outcome {
    BodyOutcome::Complete => "complete",
    BodyOutcome::Failed => "failed",
    BodyOutcome::Dropped => "dropped",
  }
}
