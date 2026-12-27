//! Per-route circuit breaker: opens when the failure ratio over a tumbling window trips the
//! threshold, then admits one half-open probe after the cool-down.

mod state;

use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use http::HeaderValue;
use http::StatusCode;
use http::header::RETRY_AFTER;
use scc::HashIndex;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::IntoMiddleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Step;
use tako_rs_core::middleware::Storable;
use tako_rs_core::middleware::from_hook;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::router_state::MatchedPath;
use tako_rs_core::types::BuildHasher;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use self::state::Limits;
use self::state::State;

type KeyFn = Box<dyn Fn(&Request) -> String + Send + Sync + 'static>;
type Classifier = Box<dyn Fn(&Response) -> bool + Send + Sync + 'static>;

pub struct CircuitBreaker {
  limits: Limits,
  open_status: StatusCode,
  retry_after_secs: u32,
  key_fn: Option<KeyFn>,
  classifier: Classifier,
}

impl Default for CircuitBreaker {
  fn default() -> Self {
    Self::new()
  }
}

impl CircuitBreaker {
  /// Trips at a 50% failure ratio once 20 requests land in a 60s window; stays open for 30s.
  pub fn new() -> Self {
    Self {
      limits: Limits {
        min_requests: 20,
        failure_ratio: 0.5,
        cool_down: nanos(Duration::from_secs(30)),
        window: nanos(Duration::from_secs(60)),
      },
      open_status: StatusCode::SERVICE_UNAVAILABLE,
      retry_after_secs: 30,
      key_fn: None,
      classifier: Box::new(|response| response.status().is_server_error()),
    }
  }

  /// Clamped to at least one second.
  pub fn window(mut self, d: Duration) -> Self {
    self.limits.window = nanos(d.max(Duration::from_secs(1)));
    self
  }

  /// Requests needed in the window before the breaker can open; at least 1.
  pub fn min_requests(mut self, n: u64) -> Self {
    self.limits.min_requests = n.max(1);
    self
  }

  /// Clamped to 0.0–1.0; a failure ratio at or above it trips the breaker. Panics on NaN.
  #[track_caller]
  pub fn failure_ratio(mut self, ratio: f32) -> Self {
    assert!(!ratio.is_nan(), "the failure ratio must be a number");
    self.limits.failure_ratio = ratio.clamp(0.0, 1.0);
    self
  }

  /// How long the breaker stays open before a half-open probe.
  pub fn cool_down(mut self, d: Duration) -> Self {
    self.limits.cool_down = nanos(d);
    self
  }

  /// Defaults to 503.
  pub fn open_status(mut self, status: StatusCode) -> Self {
    self.open_status = status;
    self
  }

  /// `Retry-After` sent with rejections; defaults to 30.
  pub fn retry_after_secs(mut self, secs: u32) -> Self {
    self.retry_after_secs = secs;
    self
  }

  /// One breaker per distinct key instead of per route; never evicted, so keep the key space
  /// bounded.
  pub fn key_fn<F>(mut self, f: F) -> Self
  where
    F: Fn(&Request) -> String + Send + Sync + 'static,
  {
    self.key_fn = Some(Box::new(f));
    self
  }

  /// Decides which responses count as failures; defaults to 5xx.
  pub fn classifier<F>(mut self, f: F) -> Self
  where
    F: Fn(&Response) -> bool + Send + Sync + 'static,
  {
    self.classifier = Box::new(f);
    self
  }

  fn layer<K>(self, key: K) -> Layer<K> {
    Layer {
      key,
      limits: self.limits,
      open_status: self.open_status,
      retry_after: self.retry_after_secs.into(),
      classifier: self.classifier,
      clock: Instant::now(),
      states: HashIndex::default(),
    }
  }
}

fn nanos(duration: Duration) -> u64 {
  u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// What names a request's breaker.
trait Keyed: Send + Sync + 'static {
  const ENTRIES: Entries;

  fn of<'r>(&self, request: &'r Request) -> Cow<'r, str>;
}

/// The route's template: with raw paths, clients could add breakers without end.
struct ByRoute;

impl Keyed for ByRoute {
  const ENTRIES: Entries = Entries::MATCHED_PATH;

  fn of<'r>(&self, request: &'r Request) -> Cow<'r, str> {
    let path = request.extensions().get::<MatchedPath>();
    path.map_or("<unmatched>", MatchedPath::as_str).into()
  }
}

impl Keyed for KeyFn {
  const ENTRIES: Entries = Entries::ALL;

  fn of<'r>(&self, request: &'r Request) -> Cow<'r, str> {
    self(request).into()
  }
}

struct Layer<K> {
  key: K,
  limits: Limits,
  open_status: StatusCode,
  retry_after: HeaderValue,
  classifier: Classifier,
  clock: Instant,
  /// Entries are never removed.
  states: HashIndex<String, Arc<State>, BuildHasher>,
}

impl<K> Layer<K> {
  fn now(&self) -> u64 {
    nanos(self.clock.elapsed())
  }

  fn state(&self, key: &str) -> &State {
    let state = (self.states)
      .peek_with(key, |_, state| Arc::as_ptr(state))
      .unwrap_or_else(|| {
        let entry = self.states.entry_sync(key.to_owned());
        Arc::as_ptr(
          entry
            .or_insert_with(|| Arc::new(State::new(self.now())))
            .get(),
        )
      });
    // SAFETY: the map keeps every state until the layer is dropped.
    unsafe { &*state }
  }

  fn rejection(&self) -> Response {
    let headers = [(RETRY_AFTER, self.retry_after.clone())];
    let body = TakoBody::from("circuit breaker open");
    (self.open_status, headers, body).into_response()
  }
}

/// A request on its way through its breaker. Dropping it frees the probe's slot, also after a
/// panic or an outer timeout; a leaked slot would reject the key forever.
struct Pass {
  state: NonNull<State>,
  probe: bool,
}

// SAFETY: the pointer is used as a shared reference, and `State` is `Sync`.
unsafe impl Send for Pass {}

impl Pass {
  fn state(&self) -> &State {
    // SAFETY: a carry goes back to the hook it came from, and that layer keeps its states.
    unsafe { self.state.as_ref() }
  }
}

impl Drop for Pass {
  fn drop(&mut self) {
    if self.probe {
      self.state().end_probe();
    }
  }
}

impl<M: Mode, K: Keyed> Hook<M> for Layer<K> {
  type Carry = Pass;

  const ENTRIES: Entries = K::ENTRIES;

  fn before(&self, req: &mut Request) -> Result<Pass, Response> {
    let state = self.state(&self.key.of(req));
    match state.admit(&self.limits, || self.now()) {
      Some(probe) => Ok(Pass {
        state: NonNull::from(state),
        probe,
      }),
      None => Err(self.rejection()),
    }
  }

  fn after(&self, pass: Pass, response: Response) -> After<M> {
    let failed = (self.classifier)(&response);
    (pass.state()).settle(&self.limits, self.now(), failed, pass.probe);
    After::Ready(response)
  }
}

impl<M: Mode> Storable<M> for CircuitBreaker {
  fn into_step(mut self) -> Step<M> {
    match self.key_fn.take() {
      Some(key) => Step::hook(self.layer(key)),
      None => Step::hook(self.layer(ByRoute)),
    }
  }
}

impl IntoMiddleware for CircuitBreaker {
  fn into_middleware(
    mut self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    let key = self.key_fn.take();
    from_hook(self.layer(key.unwrap_or_else(|| Box::new(|req| ByRoute.of(req).into_owned()))))
  }
}
