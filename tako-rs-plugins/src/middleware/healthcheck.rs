//! Liveness, readiness and drain endpoints answered without reaching the handler. A POST to
//! the drain path turns readiness into 503 so load balancers deregister before shutdown.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use http::HeaderValue;
use http::Method;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use http::header::RETRY_AFTER;
use subtle::ConstantTimeEq;
use tako_rs_core::body::TakoBody;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

type ProbeFn = Arc<
  dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>>
    + Send
    + Sync
    + 'static,
>;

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
  live_path: Arc<String>,
  ready_path: Arc<String>,
  drain_path: Arc<String>,
  drain_token: Option<Arc<String>>,
  retry_after_secs: u32,
  probes: Arc<Vec<Probe>>,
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
      live_path: Arc::new("/live".to_string()),
      ready_path: Arc::new("/ready".to_string()),
      drain_path: Arc::new("/__drain".to_string()),
      drain_token: None,
      retry_after_secs: 30,
      probes: Arc::default(),
      drained: Arc::new(AtomicBool::new(false)),
    }
  }

  pub fn live_path(mut self, p: impl Into<String>) -> Self {
    self.live_path = Arc::new(p.into());
    self
  }

  pub fn ready_path(mut self, p: impl Into<String>) -> Self {
    self.ready_path = Arc::new(p.into());
    self
  }

  pub fn drain_path(mut self, p: impl Into<String>) -> Self {
    self.drain_path = Arc::new(p.into());
    self
  }

  /// Expected `X-Drain-Token` for POST and DELETE on the drain path; without a token both
  /// always get 401.
  pub fn drain_token(mut self, t: impl Into<String>) -> Self {
    self.drain_token = Some(Arc::new(t.into()));
    self
  }

  /// `Retry-After` sent with 503 readiness responses; defaults to 30.
  pub fn retry_after_secs(mut self, secs: u32) -> Self {
    self.retry_after_secs = secs;
    self
  }

  /// Adds a readiness probe; called sequentially on every `/ready` hit.
  pub fn probe(mut self, p: Probe) -> Self {
    Arc::make_mut(&mut self.probes).push(p);
    self
  }

  /// Flips the drain gate from outside the request pipeline, e.g. a `SIGTERM` handler.
  pub fn handle(&self) -> HealthcheckHandle {
    HealthcheckHandle {
      drained: self.drained.clone(),
    }
  }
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

fn json_response(status: StatusCode, body: String) -> Response {
  let mut resp = http::Response::builder()
    .status(status)
    .body(TakoBody::from(body))
    .expect("valid health response");
  resp
    .headers_mut()
    .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
  resp
}

impl<M: Mode> Middleware<M> for Healthcheck {
  fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    let live_path = self.live_path.clone();
    let ready_path = self.ready_path.clone();
    let drain_path = self.drain_path.clone();
    let drain_token = self.drain_token.clone();
    let retry_after = self.retry_after_secs;
    let probes = self.probes.clone();
    let drained = self.drained.clone();
    async move {
      let path = req.uri().path();
      // Ignore one trailing slash, which some orchestrators append.
      let path_norm = path.strip_suffix('/').unwrap_or(path);

      if path_norm == live_path.as_str() && req.method() == Method::GET {
        return json_response(StatusCode::OK, r#"{"status":"alive"}"#.to_string());
      }

      if path_norm == ready_path.as_str() && req.method() == Method::GET {
        if drained.load(Ordering::Acquire) {
          let mut resp = json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"status":"draining"}"#.to_string(),
          );
          if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(RETRY_AFTER, v);
          }
          return resp;
        }

        let mut failures: Vec<(String, String)> = Vec::new();
        for probe in probes.iter() {
          if let Err(e) = (probe.check)().await {
            failures.push((probe.name.to_string(), e));
          }
        }

        if failures.is_empty() {
          return json_response(StatusCode::OK, r#"{"status":"ready"}"#.to_string());
        }

        let detail: Vec<serde_json::Value> = failures
          .into_iter()
          .map(|(n, e)| {
            serde_json::json!({
              "probe": n,
              "error": e,
            })
          })
          .collect();
        let body = serde_json::json!({
          "status": "unready",
          "failures": detail,
        });
        let mut resp = json_response(
          StatusCode::SERVICE_UNAVAILABLE,
          serde_json::to_string(&body).unwrap_or_default(),
        );
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
          resp.headers_mut().insert(RETRY_AFTER, v);
        }
        return resp;
      }

      if path_norm == drain_path.as_str() {
        // Writes need the token; GET only reveals what `/ready` already exposes.
        let is_write = matches!(*req.method(), Method::POST | Method::DELETE);
        if is_write {
          match drain_token.as_ref() {
            None => {
              return json_response(
                StatusCode::UNAUTHORIZED,
                r#"{"error":"drain endpoint requires Healthcheck::drain_token(...) to be configured"}"#
                  .to_string(),
              );
            }
            Some(expected) => {
              let provided = req
                .headers()
                .get("x-drain-token")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
              if !bool::from(provided.as_bytes().ct_eq(expected.as_bytes())) {
                return json_response(
                  StatusCode::UNAUTHORIZED,
                  r#"{"error":"invalid drain token"}"#.to_string(),
                );
              }
            }
          }
        }
        match *req.method() {
          Method::POST => {
            drained.store(true, Ordering::Release);
            return json_response(StatusCode::OK, r#"{"status":"draining"}"#.to_string());
          }
          Method::DELETE => {
            drained.store(false, Ordering::Release);
            return json_response(StatusCode::OK, r#"{"status":"undrained"}"#.to_string());
          }
          Method::GET => {
            let body = if drained.load(Ordering::Acquire) {
              r#"{"draining":true}"#
            } else {
              r#"{"draining":false}"#
            };
            return json_response(StatusCode::OK, body.to_string());
          }
          _ => {
            return json_response(
              StatusCode::METHOD_NOT_ALLOWED,
              r#"{"error":"use GET, POST or DELETE"}"#.to_string(),
            );
          }
        }
      }

      next.run(req).await
    }
  }
}
