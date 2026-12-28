//! Structured access log emitted once a response has ended, independent of the metrics pipeline.
//! `request_id` is set only when [`RequestId`](super::request_id::RequestId) runs first.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use http::Method;
use http::StatusCode;
use http::Version;
use http::uri::PathAndQuery;
use tako_rs_core::body::BodyOutcome;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::PeerAddr;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::router::Mode;
use tako_rs_core::server_support::is_bodiless;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::request_id::RequestIdValue;

/// Single access-log record handed to the sink.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct AccessRecord<'a> {
  pub method: &'a str,
  pub path: &'a str,
  pub version: Version,
  /// `None` when the request was dropped without an answer, as when its client left or it took
  /// longer than the router allows.
  pub status: Option<u16>,
  /// The time until the answer was ready.
  pub duration_us: u64,
  /// The time until the end of its body.
  pub total_us: u64,
  /// The size of its body, or what was sent of a stream that did not reach its end.
  pub bytes: u64,
  pub body: BodyOutcome,
  pub request_id: Option<&'a str>,
  pub peer: Option<&'a PeerAddr>,
}

type SinkFn = Arc<dyn Fn(&AccessRecord<'_>) + Send + Sync + 'static>;

pub struct AccessLog {
  sink: SinkFn,
}

impl Default for AccessLog {
  fn default() -> Self {
    Self::new()
  }
}

impl AccessLog {
  /// Logs through `tracing` at INFO with target `tako::access`. The record of a streamed
  /// response follows once its body has ended.
  pub fn new() -> Self {
    Self {
      sink: Arc::new(trace),
    }
  }

  /// Replaces the default `tracing` sink; it runs inline on the request task.
  ///
  /// # Examples
  ///
  /// ```rust
  /// use tako::middleware::access_log::AccessLog;
  /// use tako::router::Router;
  ///
  /// let router = Router::new();
  /// router.wrap(AccessLog::new().sink(|record| {
  ///     println!("{} {} {:?}", record.method, record.path, record.status);
  /// }));
  /// ```
  pub fn sink<F>(mut self, f: F) -> Self
  where
    F: Fn(&AccessRecord<'_>) + Send + Sync + 'static,
  {
    self.sink = Arc::new(f);
    self
  }
}

fn trace(record: &AccessRecord<'_>) {
  if !tracing::enabled!(target: "tako::access", tracing::Level::INFO) {
    return;
  }
  let peer = record.peer.map(PeerAddr::to_string);
  tracing::info!(
    target: "tako::access",
    method = %record.method,
    path = %record.path,
    version = ?record.version,
    status = record.status,
    duration_us = record.duration_us,
    total_us = record.total_us,
    bytes = record.bytes,
    body = match record.body {
      BodyOutcome::Complete => "complete",
      BodyOutcome::Failed => "failed",
      BodyOutcome::Dropped => "dropped",
    },
    request_id = record.request_id,
    peer = peer.as_deref(),
    "access",
  );
}

/// What the record says about the request, which the handler consumes.
#[doc(hidden)]
pub struct Arrival {
  started: Instant,
  method: Method,
  /// `None` for a CONNECT request, which has no path.
  path: Option<PathAndQuery>,
  version: Version,
  request_id: Option<Arc<str>>,
  peer: Option<PeerAddr>,
}

impl Arrival {
  fn record(
    &self,
    sink: &SinkFn,
    status: Option<StatusCode>,
    [answered, total]: [Duration; 2],
    (bytes, body): (u64, BodyOutcome),
  ) {
    sink(&AccessRecord {
      method: self.method.as_str(),
      path: self.path.as_ref().map_or("", PathAndQuery::path),
      version: self.version,
      status: status.map(|status| status.as_u16()),
      duration_us: micros(answered),
      total_us: micros(total),
      bytes,
      body,
      request_id: self.request_id.as_deref(),
      peer: self.peer.as_ref(),
    });
  }
}

fn micros(time: Duration) -> u64 {
  time.as_micros().min(u128::from(u64::MAX)) as u64
}

impl<M: Mode> Hook<M> for AccessLog {
  type Carry = Arrival;

  const ENTRIES: Entries = Entries::CONN;

  fn before(&self, req: &mut Request) -> Result<Arrival, Response> {
    let (extensions, uri) = (req.extensions(), req.uri());
    let request_id = extensions.get::<RequestIdValue>();
    Ok(Arrival {
      started: Instant::now(),
      method: req.method().clone(),
      path: uri.path_and_query().cloned(),
      version: req.version(),
      request_id: request_id.map(|id| Arc::clone(&id.0)),
      peer: extensions.get::<ConnInfo>().map(|info| info.peer.clone()),
    })
  }

  fn after(&self, arrival: Arrival, response: Response) -> After<M> {
    let (answered, status) = (arrival.started.elapsed(), response.status());
    let size = if is_bodiless(&arrival.method, status) {
      Some(0)
    } else {
      response.body().buffered_len()
    };
    if let Some(bytes) = size {
      let body = (bytes, BodyOutcome::Complete);
      arrival.record(&self.sink, Some(status), [answered; 2], body);
      return After::Ready(response);
    }
    let sink = Arc::clone(&self.sink);
    After::Ready(response.map(|body| {
      body.on_end(move |end| {
        let times = [answered, arrival.started.elapsed()];
        arrival.record(&sink, Some(status), times, (end.bytes, end.outcome));
      })
    }))
  }

  fn abandoned(&self, arrival: Arrival) {
    // A server answers a panic with 500.
    let status = std::thread::panicking().then_some(StatusCode::INTERNAL_SERVER_ERROR);
    let answered = arrival.started.elapsed();
    arrival.record(&self.sink, status, [answered; 2], (0, BodyOutcome::Dropped));
  }
}

install_hook!(AccessLog);
