use std::sync::Arc;

use http::StatusCode;
use tako_rs_core::types::Request;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Algorithm {
  /// Refills continuously at `refill_rate` per `refill_interval_ms`, up to `max_requests`.
  TokenBucket,
  /// Generic Cell Rate Algorithm at the same rate and burst; its state is one time debt.
  Gcra,
}

/// Behavior when a request cannot be keyed (unknown peer, custom key fn
/// returned `None`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnkeyedBehavior {
  /// Allow the request through without rate-limit accounting.
  Allow,
  /// Reject with the configured `status_on_limit`.
  Reject,
}

#[derive(Clone)]
pub(crate) struct Config {
  pub(crate) max_requests: u32,
  pub(crate) refill_rate: u32,
  pub(crate) refill_interval_ms: u64,
  pub(crate) status_on_limit: StatusCode,
  pub(crate) algorithm: Algorithm,
  pub(crate) on_unkeyed: UnkeyedBehavior,
  pub(crate) client_ip: bool,
  pub(crate) ipv6_prefix: u8,
}

impl Default for Config {
  fn default() -> Self {
    Self {
      max_requests: 60,
      refill_rate: 60,
      refill_interval_ms: 1_000,
      status_on_limit: StatusCode::TOO_MANY_REQUESTS,
      algorithm: Algorithm::TokenBucket,
      on_unkeyed: UnkeyedBehavior::Allow,
      client_ip: false,
      ipv6_prefix: 128,
    }
  }
}

pub(crate) type KeyFn = Arc<dyn Fn(&Request) -> Option<String> + Send + Sync + 'static>;
