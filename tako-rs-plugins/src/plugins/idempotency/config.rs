use http::HeaderName;
use http::Method;
use tako_rs_core::types::Request;

use super::identity::IdempotencyIdentity;
use super::identity::IdentitySource;
use super::plugin::IdempotencyPlugin;
use crate::stores::memory::MemoryIdempotencyStore;

/// Request attributes added to the authenticated identity's idempotency scope.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub enum Scope {
  /// The header value identifies the operation within the identity scope.
  KeyOnly,
  /// Header value combined with HTTP method and path within the identity scope.
  MethodAndPath,
}

#[derive(Clone)]
pub(super) struct Config {
  pub(super) header: HeaderName,
  pub(super) methods: Vec<Method>,
  pub(super) ttl_secs: u64,
  pub(super) scope: Scope,
  pub(super) coalesce_inflight: bool,
  pub(super) inflight_wait_timeout_ms: Option<u64>,
  pub(super) max_cached_body_bytes: usize,
  pub(super) max_request_body_bytes: usize,
  pub(super) verify_payload: bool,
  pub(super) cache_error_statuses: bool,
}

impl Default for Config {
  fn default() -> Self {
    Self {
      header: HeaderName::from_static("idempotency-key"),
      methods: vec![Method::POST],
      ttl_secs: 86400,
      scope: Scope::MethodAndPath,
      coalesce_inflight: true,
      inflight_wait_timeout_ms: None,
      max_cached_body_bytes: 1024 * 1024,
      max_request_body_bytes: 1024 * 1024,
      verify_payload: true,
      cache_error_statuses: true,
    }
  }
}

/// Configure idempotency; the default requires a trusted `IdempotencyIdentity` extension.
pub struct IdempotencyBuilder(
  Config,
  Option<std::sync::Arc<dyn crate::stores::IdempotencyStore>>,
  IdentitySource,
);

impl Default for IdempotencyBuilder {
  fn default() -> Self {
    Self::new()
  }
}

impl IdempotencyBuilder {
  pub fn new() -> Self {
    Self(Config::default(), None, IdentitySource::default())
  }
  /// Extract trusted identity after authentication; missing or empty identities return 401.
  ///
  /// `None` never falls back to request headers, extensions, or anonymous scope.
  pub fn identity_fn(
    mut self,
    f: impl Fn(&Request) -> Option<IdempotencyIdentity> + Send + Sync + 'static,
  ) -> Self {
    self.2 = IdentitySource::Extractor(std::sync::Arc::new(f));
    self
  }
  /// Share keys across callers for public operations whose responses are safe to share.
  ///
  /// This replaces the identity extractor and intentionally ignores authenticated identity.
  pub fn anonymous(mut self) -> Self {
    self.2 = IdentitySource::Anonymous;
    self
  }
  /// Use a shared backend with atomic leases and completion.
  pub fn store(mut self, store: impl crate::stores::IdempotencyStore) -> Self {
    self.1 = Some(std::sync::Arc::new(store));
    self
  }
  /// The request header with the key, `Idempotency-Key` by default.
  pub fn header(mut self, h: HeaderName) -> Self {
    self.0.header = h;
    self
  }
  /// The methods to protect, `POST` by default.
  pub fn methods(mut self, m: &[Method]) -> Self {
    self.0.methods = m.to_vec();
    self
  }
  /// How long a response can be replayed, 86,400 seconds by default.
  pub fn ttl_secs(mut self, s: u64) -> Self {
    self.0.ttl_secs = s;
    self
  }
  /// What belongs to the key, [`Scope::MethodAndPath`] by default.
  pub fn scope(mut self, s: Scope) -> Self {
    self.0.scope = s;
    self
  }
  /// Whether a request waits for a running one with the same key, `true` by default.
  pub fn coalesce_inflight(mut self, yes: bool) -> Self {
    self.0.coalesce_inflight = yes;
    self
  }
  /// The longest such wait in milliseconds; `None`, the default, waits for the end.
  pub fn inflight_wait_timeout_ms(mut self, ms: Option<u64>) -> Self {
    self.0.inflight_wait_timeout_ms = ms;
    self
  }
  /// The largest response that is kept, 1 MiB by default.
  pub fn max_cached_body_bytes(mut self, n: usize) -> Self {
    self.0.max_cached_body_bytes = n;
    self
  }
  /// The largest request that is hashed, 1 MiB by default; a larger one gets `413`.
  pub fn max_request_body_bytes(mut self, n: usize) -> Self {
    self.0.max_request_body_bytes = n;
    self
  }
  /// Whether a key with another payload gets `409`, `true` by default.
  pub fn verify_payload(mut self, yes: bool) -> Self {
    self.0.verify_payload = yes;
    self
  }
  /// Whether responses other than 2xx are kept too, `true` by default.
  pub fn cache_error_statuses(mut self, yes: bool) -> Self {
    self.0.cache_error_statuses = yes;
    self
  }
  /// Panics on a zero lifetime, with which no response could be replayed.
  #[track_caller]
  pub fn build(self) -> IdempotencyPlugin {
    let store = (self.1).unwrap_or_else(|| std::sync::Arc::new(MemoryIdempotencyStore::new()));
    IdempotencyPlugin::new(self.0, self.2, store)
  }
}
