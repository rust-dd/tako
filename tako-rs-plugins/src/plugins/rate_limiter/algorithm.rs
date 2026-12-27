use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::StatusCode;
use http::header::RETRY_AFTER;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::config::Config;
use super::config::KeyFn;
use super::config::UnkeyedBehavior;
use super::key::BucketKey;
use super::key::Keyed;
use super::key::Peer;
use super::plugin::start_janitor;
use crate::per_thread::PerThreadValue;
use crate::stores::RateLimitSnapshot;
use crate::stores::RateLimitStore;
use crate::stores::quota::Buckets;
use crate::stores::runtime;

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

fn over_limit(status: StatusCode, quota: &RateLimitSnapshot) -> Response {
  let mut resp = rejected(status);
  let headers = resp.headers_mut();
  write_headers(
    headers,
    quota.limit.into(),
    quota.remaining,
    quota.reset_secs,
  );
  headers.insert(RETRY_AFTER, quota.retry_after_secs.into());
  resp
}

/// The in-memory limiter, which never waits.
pub(crate) struct MemoryLimit<K> {
  cfg: Config,
  limit: PerThreadValue,
  key: K,
  buckets: Arc<Buckets<BucketKey>>,
  /// Whether the buckets' janitor runs.
  started: Arc<AtomicBool>,
}

impl<K: Keyed> MemoryLimit<K> {
  pub(crate) fn new(
    cfg: Config,
    key: K,
    buckets: Arc<Buckets<BucketKey>>,
    started: Arc<AtomicBool>,
  ) -> Self {
    Self {
      limit: PerThreadValue::new(cfg.max_requests.into()),
      cfg,
      key,
      buckets,
      started,
    }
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
    let new_key = || {
      if !self.started.swap(true, Ordering::Relaxed) {
        start_janitor(&self.buckets);
      }
      key.clone()
    };
    match self.buckets.take(&key, new_key, 1) {
      Ok(quota) => Ok((Some(quota.remaining), quota.reset_secs)),
      Err(quota) => Err(over_limit(self.cfg.status_on_limit, &quota)),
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
      let quota = match backend.consume(&key.storage_key(), 1).await {
        Ok(Ok(quota)) => quota,
        Ok(Err(quota)) => return over_limit(status, &quota),
        Err(error) => return runtime::unavailable(error),
      };
      let mut resp = next.run(req).await;
      let headers = resp.headers_mut();
      write_headers(
        headers,
        quota.limit.into(),
        quota.remaining,
        quota.reset_secs,
      );
      resp
    }
  }
}
