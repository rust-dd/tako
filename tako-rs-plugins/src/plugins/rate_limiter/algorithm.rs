use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::StatusCode;
use http::header::RETRY_AFTER;
use parking_lot::Mutex;
use scc::HashMap as SccHashMap;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::config::Algorithm;
use super::config::Config;
use super::config::KeyFn;
use super::config::UnkeyedBehavior;
use super::key::BucketKey;
use super::key::Keyed;
use super::key::Peer;
use super::plugin::start_janitor;
use crate::per_thread::PerThreadValue;
use crate::stores::RateLimitStore;
use crate::stores::runtime;

pub(crate) struct Bucket {
  available: f64,
  pub(crate) last_refill: Instant,
}

struct Outcome {
  limit: u32,
  allowed: bool,
  remaining: u32,
  reset_secs: u64,
  retry_after_secs: u64,
}

fn evaluate(cfg: &Config, bucket: &mut Bucket, now: Instant) -> Outcome {
  let cap = f64::from(cfg.max_requests);
  // Positive: `RateLimiterBuilder::build` rejects a zero rate or interval.
  let rate_per_sec = f64::from(cfg.refill_rate) / (cfg.refill_interval_ms as f64 / 1_000.0);
  let elapsed = now.duration_since(bucket.last_refill).as_secs_f64();
  bucket.last_refill = now;
  match cfg.algorithm {
    Algorithm::TokenBucket => {
      bucket.available = (bucket.available + elapsed * rate_per_sec).min(cap);
      let allowed = bucket.available >= 1.0;
      if allowed {
        bucket.available -= 1.0;
      }
      let remaining = bucket.available.max(0.0).floor() as u32;
      let needed = (1.0 - bucket.available).max(0.0);
      let reset_secs = (needed / rate_per_sec).ceil() as u64;
      let retry_after_secs = if allowed { 0 } else { reset_secs.max(1) };
      Outcome {
        limit: cfg.max_requests,
        allowed,
        remaining,
        reset_secs,
        retry_after_secs,
      }
    }
    Algorithm::Gcra => {
      // GCRA stores time debt in seconds, rather than the token bucket's token count.
      let increment = 1.0 / rate_per_sec;
      let burst_tolerance = cap * increment;
      bucket.available = (bucket.available - elapsed).max(0.0);
      let allowed = bucket.available + increment <= burst_tolerance;
      if allowed {
        bucket.available += increment;
      }
      let credit_used = bucket.available;
      let remaining = ((burst_tolerance - credit_used).max(0.0) * rate_per_sec).floor() as u32;
      let reset_secs = bucket.available.ceil() as u64;
      let retry_after_secs = if allowed {
        0
      } else {
        ((bucket.available + increment - burst_tolerance).max(0.0)).ceil() as u64
      };
      Outcome {
        limit: cfg.max_requests,
        allowed,
        remaining,
        reset_secs,
        retry_after_secs: retry_after_secs.max(1),
      }
    }
  }
}

const LIMIT: HeaderName = HeaderName::from_static("ratelimit-limit");
const REMAINING: HeaderName = HeaderName::from_static("ratelimit-remaining");
const RESET: HeaderName = HeaderName::from_static("ratelimit-reset");

/// Inner middleware decisions survive outer limiters on the response path.
fn write_headers(headers: &mut HeaderMap, limit: HeaderValue, remaining: u32, reset_secs: u64) {
  headers.entry(LIMIT).or_insert(limit);
  headers.entry(REMAINING).or_insert_with(|| remaining.into());
  headers.entry(RESET).or_insert_with(|| reset_secs.into());
}

fn rejected(status: StatusCode) -> Response {
  let mut resp = Response::new(TakoBody::empty());
  *resp.status_mut() = status;
  resp
}

fn over_limit(status: StatusCode, outcome: &Outcome) -> Response {
  let mut resp = rejected(status);
  let headers = resp.headers_mut();
  write_headers(
    headers,
    outcome.limit.into(),
    outcome.remaining,
    outcome.reset_secs,
  );
  headers.insert(RETRY_AFTER, outcome.retry_after_secs.into());
  resp
}

pub(crate) type Buckets = SccHashMap<BucketKey, Mutex<Bucket>>;

/// The in-memory limiter, which never waits.
pub(crate) struct MemoryLimit<K> {
  cfg: Config,
  limit: PerThreadValue,
  key: K,
  buckets: Arc<Buckets>,
  /// Whether the buckets' janitor runs.
  started: Arc<AtomicBool>,
}

impl<K: Keyed> MemoryLimit<K> {
  pub(crate) fn new(cfg: Config, key: K, buckets: Arc<Buckets>, started: Arc<AtomicBool>) -> Self {
    Self {
      limit: PerThreadValue::new(cfg.max_requests.into()),
      cfg,
      key,
      buckets,
      started,
    }
  }

  fn consume(&self, key: BucketKey) -> Outcome {
    let now = Instant::now();
    let consume = |bucket: &Mutex<Bucket>| evaluate(&self.cfg, &mut bucket.lock(), now);
    if let Some(outcome) = (self.buckets).read_sync(&key, |_, bucket| consume(bucket)) {
      return outcome;
    }
    if !self.started.swap(true, Ordering::Relaxed) {
      start_janitor(&self.buckets, &self.cfg);
    }
    let bucket = (self.buckets.entry_sync(key)).or_insert_with(|| {
      Mutex::new(Bucket {
        available: match self.cfg.algorithm {
          Algorithm::TokenBucket => f64::from(self.cfg.max_requests),
          Algorithm::Gcra => 0.0,
        },
        last_refill: now,
      })
    });
    consume(bucket.get())
  }
}

impl<M: Mode, K: Keyed> Hook<M> for MemoryLimit<K> {
  /// The requests left, unless the request has no key, and the seconds to a reset.
  type Carry = (Option<u32>, u64);

  const ENTRIES: Entries = K::ENTRIES;

  fn before(&self, req: &mut Request) -> Result<Self::Carry, Response> {
    let Some(key) = self.key.of(req, &self.cfg) else {
      return match self.cfg.on_unkeyed {
        UnkeyedBehavior::Allow => Ok((None, 0)),
        UnkeyedBehavior::Reject => Err(rejected(self.cfg.status_on_limit)),
      };
    };
    let outcome = self.consume(key);
    if outcome.allowed {
      Ok((Some(outcome.remaining), outcome.reset_secs))
    } else {
      Err(over_limit(self.cfg.status_on_limit, &outcome))
    }
  }

  fn after(&self, (remaining, reset_secs): Self::Carry, mut response: Response) -> After<M> {
    if let Some(remaining) = remaining {
      let limit = self.limit.get();
      write_headers(response.headers_mut(), limit, remaining, reset_secs);
    }
    After::Ready(response)
  }
}

/// The limiter over a shared backend.
pub struct RateLimiterLayer {
  pub(crate) cfg: Config,
  pub(crate) key_fn: Option<KeyFn>,
  pub(crate) backend: Arc<dyn RateLimitStore>,
  /// Whether the backend's sweep runs.
  pub(crate) started: Arc<AtomicBool>,
}

impl<M: Mode> Middleware<M> for RateLimiterLayer {
  fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    if !self.started.load(Ordering::Relaxed) && !self.started.swap(true, Ordering::Relaxed) {
      runtime::sweep(&self.backend, Duration::from_secs(150), |backend| {
        Box::pin(async move { backend.sweep().await })
      });
    }
    let key = match &self.key_fn {
      Some(key_fn) => key_fn.of(&req, &self.cfg),
      None => Peer.of(&req, &self.cfg),
    };
    let backend = Arc::clone(&self.backend);
    let status = self.cfg.status_on_limit;
    let on_unkeyed = self.cfg.on_unkeyed;
    async move {
      let Some(key) = key else {
        return match on_unkeyed {
          UnkeyedBehavior::Allow => next.run(req).await,
          UnkeyedBehavior::Reject => rejected(status),
        };
      };
      let (allowed, snapshot) = match backend.consume(&key.storage_key(), 1).await {
        Ok(Ok(snapshot)) => (true, snapshot),
        Ok(Err(snapshot)) => (false, snapshot),
        Err(error) => return runtime::unavailable(error),
      };
      let outcome = Outcome {
        limit: snapshot.limit,
        allowed,
        remaining: snapshot.remaining,
        reset_secs: snapshot.reset_secs,
        retry_after_secs: snapshot.retry_after_secs,
      };
      if !outcome.allowed {
        return over_limit(status, &outcome);
      }
      let mut resp = next.run(req).await;
      write_headers(
        resp.headers_mut(),
        outcome.limit.into(),
        outcome.remaining,
        outcome.reset_secs,
      );
      resp
    }
  }
}
