//! Liveness, readiness and drain endpoints answered without reaching the handler. A POST to
//! the drain path turns readiness into 503 so load balancers deregister before shutdown.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use http::header::RETRY_AFTER;
use subtle::ConstantTimeEq;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::IntoMiddleware;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Step;
use tako_rs_core::middleware::Storable;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use crate::check;

type ProbeFn =
  Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

/// A failed check's error message is reported in the readiness response body.
#[derive(Clone)]
pub struct Probe {
  pub name: &'static str,
  check: ProbeFn,
}

impl Probe {
  pub fn new<F, Fut>(name: &'static str, f: F) -> Self
  where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), String>> + Send + 'static,
  {
    Self {
      name,
      check: Arc::new(move || Box::pin(f())),
    }
  }
}

pub struct Healthcheck {
  live_path: String,
  ready_path: String,
  drain_path: String,
  drain_token: Option<String>,
  retry_after_secs: u32,
  probes: Vec<Probe>,
  probe_timeout: Duration,
  drained: Arc<AtomicBool>,
}

impl Default for Healthcheck {
  fn default() -> Self {
    Self::new()
  }
}

impl Healthcheck {
  /// Serves `/live`, `/ready` and `/__drain`.
  pub fn new() -> Self {
    Self {
      live_path: "/live".to_string(),
      ready_path: "/ready".to_string(),
      drain_path: "/__drain".to_string(),
      drain_token: None,
      retry_after_secs: 30,
      probes: Vec::new(),
      probe_timeout: Duration::from_secs(5),
      drained: Arc::new(AtomicBool::new(false)),
    }
  }

  /// Panics on a path that does not start with `/`.
  #[track_caller]
  pub fn live_path(mut self, p: impl Into<String>) -> Self {
    self.live_path = endpoint(p.into());
    self
  }

  /// Panics on a path that does not start with `/`.
  #[track_caller]
  pub fn ready_path(mut self, p: impl Into<String>) -> Self {
    self.ready_path = endpoint(p.into());
    self
  }

  /// Panics on a path that does not start with `/`.
  #[track_caller]
  pub fn drain_path(mut self, p: impl Into<String>) -> Self {
    self.drain_path = endpoint(p.into());
    self
  }

  /// Expected `X-Drain-Token` for POST and DELETE on the drain path; without a token both
  /// always get 401. Panics on an empty token, or one with white space around it.
  #[track_caller]
  pub fn drain_token(mut self, t: impl Into<String>) -> Self {
    self.drain_token = Some(check::secret("drain token", t.into()));
    self
  }

  /// `Retry-After` sent with 503 readiness responses; defaults to 30.
  pub fn retry_after_secs(mut self, secs: u32) -> Self {
    self.retry_after_secs = secs;
    self
  }

  /// Adds a readiness probe. Every `/ready` request runs all of them side by side.
  pub fn probe(mut self, p: Probe) -> Self {
    self.probes.push(p);
    self
  }

  /// How long a probe may take before it counts as failed, 5 s by default.
  pub fn probe_timeout(mut self, timeout: Duration) -> Self {
    self.probe_timeout = timeout;
    self
  }

  /// Flips the drain gate from outside the request pipeline, such as in the server builder's
  /// `on_shutdown`.
  pub fn handle(&self) -> HealthcheckHandle {
    HealthcheckHandle {
      drained: self.drained.clone(),
    }
  }
}

#[track_caller]
fn endpoint(path: String) -> String {
  without_slash(&check::path(path)).to_owned()
}

/// `path` without one trailing slash, which some orchestrators append.
fn without_slash(path: &str) -> &str {
  path.strip_suffix('/').unwrap_or(path)
}

#[derive(Clone)]
pub struct HealthcheckHandle {
  drained: Arc<AtomicBool>,
}

impl HealthcheckHandle {
  /// Marks the instance as draining (subsequent `/ready` returns 503).
  pub fn drain(&self) {
    self.drained.store(true, Ordering::Release);
  }

  /// Reverses a previous drain. Useful in tests.
  pub fn undrain(&self) {
    self.drained.store(false, Ordering::Release);
  }

  pub fn is_draining(&self) -> bool {
    self.drained.load(Ordering::Acquire)
  }
}

/// How a request for one of the endpoints is answered.
enum Reply {
  Now(Response),
  /// Ready, unless a probe fails.
  Probe,
}

fn json(status: StatusCode, body: impl Into<TakoBody>) -> Response {
  let content_type = HeaderValue::from_static("application/json");
  (status, [(CONTENT_TYPE, content_type)], body.into()).into_response()
}

fn ready() -> Response {
  json(StatusCode::OK, r#"{"status":"ready"}"#)
}

impl Healthcheck {
  /// `None` for a request that is not for one of the endpoints.
  fn reply(&self, req: &Request) -> Option<Reply> {
    let path = req.uri().path();
    let path = without_slash(path);
    let get = req.method() == Method::GET;
    if get && path == self.live_path {
      let alive = r#"{"status":"alive"}"#;
      return Some(Reply::Now(json(StatusCode::OK, alive)));
    }
    if get && path == self.ready_path {
      let draining = self.drained.load(Ordering::Acquire);
      let draining = draining.then(|| self.unready(r#"{"status":"draining"}"#));
      return Some(draining.map_or(Reply::Probe, Reply::Now));
    }
    (path == self.drain_path).then(|| Reply::Now(self.drain(req)))
  }

  fn unready(&self, body: impl Into<TakoBody>) -> Response {
    let mut response = json(StatusCode::SERVICE_UNAVAILABLE, body);
    (response.headers_mut()).insert(RETRY_AFTER, self.retry_after_secs.into());
    response
  }

  fn drain(&self, req: &Request) -> Response {
    // Writes need the token; GET only reveals what `/ready` already exposes.
    if matches!(*req.method(), Method::POST | Method::DELETE) {
      let Some(expected) = &self.drain_token else {
        return json(
          StatusCode::UNAUTHORIZED,
          r#"{"error":"drain endpoint requires Healthcheck::drain_token(...) to be configured"}"#,
        );
      };
      let provided = req.headers().get("x-drain-token");
      let provided = provided.map_or(b"".as_slice(), HeaderValue::as_bytes);
      if !bool::from(provided.ct_eq(expected.as_bytes())) {
        let invalid = r#"{"error":"invalid drain token"}"#;
        return json(StatusCode::UNAUTHORIZED, invalid);
      }
    }
    let (status, body) = match *req.method() {
      Method::POST => {
        self.drained.store(true, Ordering::Release);
        (StatusCode::OK, r#"{"status":"draining"}"#)
      }
      Method::DELETE => {
        self.drained.store(false, Ordering::Release);
        (StatusCode::OK, r#"{"status":"undrained"}"#)
      }
      Method::GET if self.drained.load(Ordering::Acquire) => {
        (StatusCode::OK, r#"{"draining":true}"#)
      }
      Method::GET => (StatusCode::OK, r#"{"draining":false}"#),
      _ => {
        let error = r#"{"error":"use GET, POST or DELETE"}"#;
        (StatusCode::METHOD_NOT_ALLOWED, error)
      }
    };
    json(status, body)
  }

  async fn probe_all(&self) -> Response {
    let checks = self.probes.iter().map(async |probe| {
      let checked = tako_rs_core::time::timeout(self.probe_timeout, (probe.check)()).await;
      let error = checked
        .unwrap_or_else(|_| Err("timed out".to_owned()))
        .err()?;
      Some(serde_json::json!({ "probe": probe.name, "error": error }))
    });
    let failures = futures_util::future::join_all(checks).await;
    let failures = failures.into_iter().flatten().collect::<Vec<_>>();
    if failures.is_empty() {
      return ready();
    }
    let body = serde_json::json!({ "status": "unready", "failures": failures });
    self.unready(body.to_string())
  }
}

/// A [`Healthcheck`] without probes, which never waits.
struct Unprobed(Healthcheck);

impl<M: Mode> Hook<M> for Unprobed {
  type Carry = ();

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<(), Response> {
    match self.0.reply(req) {
      None => Ok(()),
      Some(Reply::Now(response)) => Err(response),
      Some(Reply::Probe) => Err(ready()),
    }
  }

  fn after(&self, (): (), response: Response) -> After<M> {
    After::Ready(response)
  }
}

/// A [`Healthcheck`] whose probes a request may wait for.
pub struct HealthcheckLayer(Arc<Healthcheck>);

impl<M: Mode> Middleware<M> for HealthcheckLayer {
  fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    let health = Arc::clone(&self.0);
    async move {
      match health.reply(&req) {
        None => next.run(req).await,
        Some(Reply::Now(response)) => response,
        Some(Reply::Probe) => health.probe_all().await,
      }
    }
  }
}

impl<M: Mode> Storable<M> for Healthcheck
where
  HealthcheckLayer: Storable<M>,
{
  fn into_step(self) -> Step<M> {
    if self.probes.is_empty() {
      Step::hook(Unprobed(self))
    } else {
      HealthcheckLayer(Arc::new(self)).into_step()
    }
  }
}

impl IntoMiddleware for Healthcheck {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    HealthcheckLayer(Arc::new(self)).into_middleware()
  }
}
