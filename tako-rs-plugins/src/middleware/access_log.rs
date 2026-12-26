//! Structured access log emitted after each response, independent of the metrics pipeline.
//! `request_id` is set only when [`RequestId`](super::request_id::RequestId) runs first.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use http::Method;
use http::Version;
use http::uri::PathAndQuery;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::PeerAddr;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::IntoMiddleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Step;
use tako_rs_core::middleware::Storable;
use tako_rs_core::middleware::from_hook;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::request_id::RequestIdValue;

/// Single access-log record handed to the sink.
#[derive(Debug, Clone, Copy)]
pub struct AccessRecord<'a> {
  pub method: &'a str,
  pub path: &'a str,
  pub version: Version,
  pub status: u16,
  pub duration_us: u64,
  pub request_id: Option<&'a str>,
  pub peer: Option<&'a PeerAddr>,
}

type SinkFn = Box<dyn Fn(&AccessRecord<'_>) + Send + Sync + 'static>;

pub struct AccessLog {
  sink: SinkFn,
}

impl Default for AccessLog {
  fn default() -> Self {
    Self::new()
  }
}

impl AccessLog {
  /// Logs through `tracing` at INFO with target `tako::access`.
  pub fn new() -> Self {
    Self {
      sink: Box::new(trace),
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
  ///     println!("{} {} {}", record.method, record.path, record.status);
  /// }));
  /// ```
  pub fn sink<F>(mut self, f: F) -> Self
  where
    F: Fn(&AccessRecord<'_>) + Send + Sync + 'static,
  {
    self.sink = Box::new(f);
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
    let elapsed = arrival.started.elapsed();
    (self.sink)(&AccessRecord {
      method: arrival.method.as_str(),
      path: arrival.path.as_ref().map_or("", PathAndQuery::path),
      version: arrival.version,
      status: response.status().as_u16(),
      duration_us: elapsed.as_micros().min(u128::from(u64::MAX)) as u64,
      request_id: arrival.request_id.as_deref(),
      peer: arrival.peer.as_ref(),
    });
    After::Ready(response)
  }
}

impl<M: Mode> Storable<M> for AccessLog {
  fn into_step(self) -> Step<M> {
    Step::hook(self)
  }
}

impl IntoMiddleware for AccessLog {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    from_hook(self)
  }
}
