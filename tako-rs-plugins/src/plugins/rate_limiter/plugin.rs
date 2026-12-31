use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Result;
use http::StatusCode;
use tako_rs_core::middleware::Storable;
use tako_rs_core::plugins::TakoPlugin;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::types::Request;

use super::algorithm::MemoryLimit;
use super::algorithm::RateLimiterLayer;
use super::config::Algorithm;
use super::config::Config;
use super::config::KeyFn;
use super::config::UnkeyedBehavior;
use super::key::BucketKey;
use super::key::Peer;
use crate::stores::RateLimitStore;
use crate::stores::quota::Buckets;
use crate::stores::quota::Quota;
use crate::stores::runtime;

#[cfg(test)]
mod tests;

/// Defaults: a token bucket of 60 requests refilled every second, keyed by peer IPv4 or IPv6 /64.
pub struct RateLimiterBuilder {
  cfg: Config,
  key_fn: Option<KeyFn>,
  backend: Option<Arc<dyn RateLimitStore>>,
}

impl Default for RateLimiterBuilder {
  fn default() -> Self {
    Self::new()
  }
}

impl RateLimiterBuilder {
  pub fn new() -> Self {
    Self {
      cfg: Config::default(),
      key_fn: None,
      backend: None,
    }
  }

  /// Use a shared backend, which owns its quota and expiration policy.
  /// Local capacity/refill/algorithm settings apply only to the default memory limiter.
  pub fn store(mut self, store: impl RateLimitStore) -> Self {
    self.backend = Some(Arc::new(store));
    self
  }

  /// Burst capacity.
  pub fn max_requests(mut self, n: u32) -> Self {
    self.cfg.max_requests = n;
    self
  }

  /// Requests that come back each interval, up to the burst: the sustained rate.
  pub fn refill_rate(mut self, n: u32) -> Self {
    self.cfg.refill_rate = n;
    self
  }

  pub fn refill_interval_ms(mut self, ms: u64) -> Self {
    self.cfg.refill_interval_ms = ms.max(1);
    self
  }

  /// Of a refused request; 429 by default.
  pub fn status(mut self, st: StatusCode) -> Self {
    self.cfg.status_on_limit = st;
    self
  }

  pub fn algorithm(mut self, a: Algorithm) -> Self {
    self.cfg.algorithm = a;
    self
  }

  pub fn on_unkeyed(mut self, b: UnkeyedBehavior) -> Self {
    self.cfg.on_unkeyed = b;
    self
  }

  /// Resolve the client IP using the router's trusted-proxy `IpAddrConfig`.
  /// Without trusted proxies this still uses the transport peer. Defaults to false.
  pub fn client_ip(mut self, enabled: bool) -> Self {
    self.cfg.client_ip = enabled;
    self
  }

  /// How much of an IPv6 address names a client: 64 bits by default, since one client usually has
  /// a whole /64; 128 counts every address alone. Panics above 128.
  #[track_caller]
  pub fn ipv6_prefix(mut self, prefix: u8) -> Self {
    assert!(prefix <= 128, "IPv6 prefix must be at most 128");
    self.cfg.ipv6_prefix = prefix;
    self
  }

  /// Replaces the peer-IP key, e.g. per route and IP or per tenant header; `None` follows
  /// [`Self::on_unkeyed`].
  pub fn key_fn<F>(mut self, f: F) -> Self
  where
    F: Fn(&Request) -> Option<String> + Send + Sync + 'static,
  {
    self.key_fn = Some(Arc::new(f));
    self
  }

  /// Burst and refill of `n` per second.
  pub fn requests_per_second(mut self, n: u32) -> Self {
    self.cfg.max_requests = n;
    self.cfg.refill_rate = n;
    self.cfg.refill_interval_ms = 1_000;
    self
  }

  /// Burst and refill of `n` per minute.
  pub fn requests_per_minute(mut self, n: u32) -> Self {
    self.cfg.max_requests = n;
    self.cfg.refill_rate = n;
    self.cfg.refill_interval_ms = 60_000;
    self
  }

  /// Panics on a zero `refill_rate` or `max_requests`: a zero rate breaks GCRA's arithmetic and
  /// a zero cap silently denies every request.
  #[track_caller]
  pub fn build(self) -> RateLimiterPlugin {
    assert!(
      self.cfg.refill_rate > 0,
      "RateLimiter::refill_rate must be > 0 (zero rate produces INFINITY in GCRA)"
    );
    assert!(
      self.cfg.max_requests > 0,
      "RateLimiter::max_requests must be > 0 (zero cap silently denies every request)"
    );
    let interval_secs = self.cfg.refill_interval_ms as f64 / 1_000.0;
    let quota = Quota {
      limit: self.cfg.max_requests,
      per_sec: f64::from(self.cfg.refill_rate) / interval_secs,
      resets_whole: self.cfg.algorithm == Algorithm::Gcra,
    };
    RateLimiterPlugin {
      cfg: self.cfg,
      backend: self.backend,
      key_fn: self.key_fn,
      store: Arc::new(Buckets::new(quota)),
      task_started: Arc::new(AtomicBool::new(false)),
    }
  }
}

#[derive(Clone)]
#[doc(alias = "rate_limiter")]
#[doc(alias = "ratelimit")]
pub struct RateLimiterPlugin {
  cfg: Config,
  key_fn: Option<KeyFn>,
  store: Arc<Buckets<BucketKey>>,
  backend: Option<Arc<dyn RateLimitStore>>,
  task_started: Arc<AtomicBool>,
}

impl<M: Mode> TakoPlugin<M> for RateLimiterPlugin
where
  RateLimiterLayer: Storable<M>,
{
  fn name(&self) -> &'static str {
    "RateLimiterPlugin"
  }

  fn setup(&self, router: &Router<M>) -> Result<()> {
    let (cfg, buckets) = (self.cfg.clone(), Arc::clone(&self.store));
    let started = Arc::clone(&self.task_started);
    match (&self.backend, &self.key_fn) {
      (Some(backend), key_fn) => router.wrap(RateLimiterLayer {
        cfg,
        key_fn: key_fn.clone(),
        backend: Arc::clone(backend),
        started,
      }),
      (None, Some(key_fn)) => {
        router.hook(MemoryLimit::new(cfg, Arc::clone(key_fn), buckets, started))
      }
      (None, None) => router.hook(MemoryLimit::new(cfg, Peer, buckets, started)),
    };
    Ok(())
  }
}

/// How often the keys that have their whole burst again are dropped.
const EVICTION: Duration = Duration::from_secs(150);

/// Starts the task that evicts such keys. Only requests call this: a router may be set up
/// before there is a runtime.
pub(super) fn start_janitor(buckets: &Arc<Buckets<BucketKey>>) {
  let buckets = Arc::downgrade(buckets);
  runtime::spawn(async move {
    loop {
      runtime::sleep(EVICTION).await;
      let Some(buckets) = buckets.upgrade() else {
        break;
      };
      buckets.evict().await;
    }
  });
}
