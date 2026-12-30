//! Async backends that stateful middleware accept through `.store(...)`. Remote stores must make
//! quota consumption and idempotency leases atomic in the shared backend itself.

use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;

pub mod contract;
pub mod jwks;
pub mod memory;
pub(crate) mod quota;
pub(crate) mod runtime;

/// A backend failure. Middleware logs the cause and fails closed.
pub type StoreResult<T> = Result<T, tako_rs_core::types::BoxError>;

/// An opaque session blob and the version a write must name to replace it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StoredSession {
  pub data: Vec<u8>,
  /// Issued by the backend, and never again for the same id.
  pub version: String,
}

impl StoredSession {
  #[must_use]
  pub fn new(data: Vec<u8>, version: impl Into<String>) -> Self {
    Self {
      data,
      version: version.into(),
    }
  }
}

/// Session backends. Each write compares the version and applies in one atomic step; it returns
/// false, changing nothing, when the session is gone or was written since it was loaded.
#[async_trait]
pub trait SessionStore: Send + Sync + 'static {
  /// Return only live sessions, with their current version.
  async fn load(&self, id: &str) -> StoreResult<Option<StoredSession>>;
  /// Store a session under a new version without overwriting a live id.
  async fn create(&self, id: &str, data: Vec<u8>, ttl: Duration) -> StoreResult<bool>;
  /// Replace the data and give it a new version. Never insert a missing id.
  async fn update(
    &self,
    id: &str,
    version: &str,
    data: Vec<u8>,
    ttl: Duration,
  ) -> StoreResult<bool>;
  /// Restart the lifetime and leave the data and the version as they are.
  async fn touch(&self, id: &str, version: &str, ttl: Duration) -> StoreResult<bool>;
  /// Replace the data and move it to an unused id, under a new version.
  async fn rotate(
    &self,
    id: &str,
    version: &str,
    new_id: &str,
    data: Vec<u8>,
    ttl: Duration,
  ) -> StoreResult<bool>;
  async fn remove(&self, id: &str, version: &str) -> StoreResult<bool>;
  /// Optional cleanup for expired entries; remote stores can use database TTLs.
  async fn sweep(&self) -> StoreResult<()> {
    Ok(())
  }
}

/// A quota decision: allowed or rejected, each with its response metadata.
pub type RateLimitDecision = Result<RateLimitSnapshot, RateLimitSnapshot>;

/// Atomically consume quota. The backend owns capacity, refill, and expiry policy.
#[async_trait]
pub trait RateLimitStore: Send + Sync + 'static {
  async fn consume(&self, key: &str, cost: u32) -> StoreResult<RateLimitDecision>;
  async fn sweep(&self) -> StoreResult<()> {
    Ok(())
  }
}

/// Response metadata returned by a rate-limit backend.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RateLimitSnapshot {
  pub limit: u32,
  pub remaining: u32,
  pub reset_secs: u64,
  pub retry_after_secs: u64,
}

impl RateLimitSnapshot {
  /// With both times at zero.
  #[must_use]
  pub fn new(limit: u32, remaining: u32) -> Self {
    Self {
      limit,
      remaining,
      reset_secs: 0,
      retry_after_secs: 0,
    }
  }

  #[must_use]
  pub fn reset_secs(mut self, seconds: u64) -> Self {
    self.reset_secs = seconds;
    self
  }

  #[must_use]
  pub fn retry_after_secs(mut self, seconds: u64) -> Self {
    self.retry_after_secs = seconds;
    self
  }
}

/// The result of atomically acquiring an idempotency key.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum IdempotencyBegin {
  /// An opaque lease token owned by this request.
  Acquired(String),
  /// A live pending or completed entry owned by another request.
  Existing(IdempotencyEntry),
}

/// Lease expiry must exceed the longest handler run, and completion or removal must compare the
/// lease token atomically so an expired owner cannot clobber a newer request's result.
#[async_trait]
pub trait IdempotencyStore: Send + Sync + 'static {
  async fn get(&self, key: &str) -> StoreResult<Option<IdempotencyEntry>>;
  async fn begin(&self, key: &str, payload_sig: [u8; 32]) -> StoreResult<IdempotencyBegin>;
  async fn complete(
    &self,
    key: &str,
    lease: &str,
    entry: IdempotencyEntry,
    ttl: Duration,
  ) -> StoreResult<bool>;
  async fn remove(&self, key: &str, lease: &str) -> StoreResult<bool>;
  /// Wait for another owner. Remote stores can override polling with pub/sub.
  async fn wait(
    &self,
    key: &str,
    timeout: Option<Duration>,
  ) -> StoreResult<Option<IdempotencyEntry>> {
    let started = std::time::Instant::now();
    loop {
      let entry = self.get(key).await?;
      if entry.as_ref().is_none_or(|entry| entry.completed) {
        return Ok(entry);
      }
      let delay = timeout.map_or(Duration::from_millis(20), |limit| {
        limit
          .saturating_sub(started.elapsed())
          .min(Duration::from_millis(20))
      });
      if delay.is_zero() {
        return Ok(entry);
      }
      runtime::sleep(delay).await;
    }
  }
  async fn sweep(&self) -> StoreResult<()> {
    Ok(())
  }
}

/// An idempotency record with serializable response bytes.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct IdempotencyEntry {
  pub status: u16,
  pub headers: Vec<(String, Vec<u8>)>,
  pub body: bytes::Bytes,
  pub payload_sig: [u8; 32],
  pub completed: bool,
}

impl IdempotencyEntry {
  /// The entry of a request whose handler still runs.
  #[must_use]
  pub fn pending(payload_sig: [u8; 32]) -> Self {
    Self {
      status: 0,
      headers: Vec::new(),
      body: bytes::Bytes::new(),
      payload_sig,
      completed: false,
    }
  }

  /// The entry of a request that was answered.
  #[must_use]
  pub fn completed(
    payload_sig: [u8; 32],
    status: u16,
    headers: Vec<(String, Vec<u8>)>,
    body: impl Into<bytes::Bytes>,
  ) -> Self {
    Self {
      status,
      headers,
      body: body.into(),
      payload_sig,
      completed: true,
    }
  }
}

/// A verification key bound to one JWT algorithm, preventing cross-algorithm reuse. Clones share
/// the key.
#[derive(Clone)]
pub struct VerificationKey(Arc<KeyParts>);

struct KeyParts {
  algorithm: String,
  bytes: Vec<u8>,
  decoded: OnceLock<Arc<dyn Any + Send + Sync>>,
}

impl VerificationKey {
  /// The bundled verifier takes raw MAC bytes or a public key in DER.
  pub fn new(algorithm: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
    Self(Arc::new(KeyParts {
      algorithm: algorithm.into(),
      bytes: bytes.into(),
      decoded: OnceLock::new(),
    }))
  }

  pub fn algorithm(&self) -> &str {
    &self.0.algorithm
  }

  pub fn bytes(&self) -> &[u8] {
    &self.0.bytes
  }

  /// The key as the type of a verifier, which `decode` reads on the first call only.
  pub fn decoded<T, E>(&self, decode: impl FnOnce(&[u8]) -> Result<T, E>) -> Result<Arc<T>, E>
  where
    T: Send + Sync + 'static,
  {
    let kept = self.0.decoded.get().cloned();
    if let Some(key) = kept.and_then(|key| key.downcast::<T>().ok()) {
      return Ok(key);
    }
    let key = Arc::new(decode(&self.0.bytes)?);
    let _ = self.0.decoded.set(key.clone());
    Ok(key)
  }
}

/// Leaves out the bytes, which are a secret in the case of a MAC.
impl fmt::Debug for VerificationKey {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("VerificationKey")
      .field("algorithm", &self.0.algorithm)
      .finish_non_exhaustive()
  }
}

/// Candidate keys for a JWT `kid`, encoded as the verifier expects. An empty list falls back to
/// the verifier's static keys; provider errors and failed signatures fail closed.
#[async_trait]
pub trait JwksProvider: Send + Sync + 'static {
  async fn keys_for(&self, kid: &str) -> StoreResult<Vec<VerificationKey>>;
}

/// Tokens bound to a session identity; single-use validation must be atomic.
#[async_trait]
pub trait CsrfTokenStore: Send + Sync + 'static {
  async fn issue(&self, session_id: &str, ttl: Duration) -> StoreResult<String>;
  async fn validate(&self, session_id: &str, token: &str, single_use: bool) -> StoreResult<bool>;
  async fn sweep(&self) -> StoreResult<()> {
    Ok(())
  }
}
