//! Apollo Persisted Queries: a client may send only a query's `sha256Hash` and, on
//! `PERSISTED_QUERY_NOT_FOUND`, retry with the full query, which is then cached.

use std::any::TypeId;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::Digest;
use sha2::Sha256;

use crate::cache::Cache;
use crate::cache::Kept;
use crate::graphql::request::OverGet;
use crate::graphql::request::is_mutation;

/// Cache of persisted queries keyed by their hash.
#[async_trait]
pub trait PersistedQueryStore: Send + Sync + 'static {
  /// Looks up a query by its lowercase hex SHA-256.
  async fn get(&self, hash: &str) -> Option<String>;
  async fn put(&self, hash: String, query: String);
}

/// Memory for queries unless [`with_limits`](MemoryPersistedQueryStore::with_limits) sets it.
const MAX_BYTES: usize = 16 * 1024 * 1024;

/// In-memory store; when it is full, queries that were not used lately make room.
#[derive(Clone)]
pub struct MemoryPersistedQueryStore {
  /// Limited by bytes and by the number of queries.
  queries: Arc<Cache<Box<str>>>,
}

impl Default for MemoryPersistedQueryStore {
  fn default() -> Self {
    Self::new()
  }
}

impl MemoryPersistedQueryStore {
  /// Creates a store of up to 1024 queries and 16 MiB.
  pub fn new() -> Self {
    Self::with_max_entries(1024)
  }

  /// A store of up to 16 MiB; a `max_entries` of 0 is treated as 1.
  pub fn with_max_entries(max_entries: usize) -> Self {
    Self::with_limits(max_entries, MAX_BYTES)
  }

  /// Limits the queries by their number and by the memory they take. One that is larger than
  /// `max_bytes` is not kept, so its clients send it each time.
  pub fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
    let limits = [max_bytes as u64, max_entries.max(1) as u64];
    Self {
      queries: Arc::new(Cache::new(limits)),
    }
  }
}

#[async_trait]
impl PersistedQueryStore for MemoryPersistedQueryStore {
  async fn get(&self, hash: &str) -> Option<String> {
    self.queries.get(hash).map(|kept| kept.value().to_string())
  }

  async fn put(&self, hash: String, query: String) {
    if self.queries.get(&hash).is_none() {
      let bytes = size_of::<Kept<Box<str>>>() + 2 * hash.len() + query.len();
      let kept = Kept::new(&hash, query.into_boxed_str(), [bytes as u64, 1]);
      self.queries.insert(Arc::new(kept));
    }
  }
}

/// Errors emitted by [`process`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ApqError {
  /// The hash is not cached; the client should retry with the full query.
  PersistedQueryNotFound,
  /// The request carries both a query and a hash, and they do not match.
  HashMismatch,
  /// `extensions.persistedQuery.version` was not `1`.
  UnsupportedVersion,
  /// The hash of a GET is that of a mutation.
  MutationOverGet,
}

impl ApqError {
  /// The Apollo `extensions.code` to report, e.g. `PERSISTED_QUERY_NOT_FOUND`.
  pub fn extensions_code(&self) -> &'static str {
    match self {
      ApqError::PersistedQueryNotFound => "PERSISTED_QUERY_NOT_FOUND",
      ApqError::HashMismatch => "PERSISTED_QUERY_HASH_MISMATCH",
      ApqError::UnsupportedVersion => "PERSISTED_QUERY_UNSUPPORTED_VERSION",
      ApqError::MutationOverGet => "PERSISTED_QUERY_MUTATION_OVER_GET",
    }
  }
}

impl std::fmt::Display for ApqError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(match self {
      Self::PersistedQueryNotFound => "persisted query not found",
      Self::HashMismatch => "the persisted query hash does not match the query",
      Self::UnsupportedVersion => "unsupported persisted query version",
      Self::MutationOverGet => "a persisted mutation needs a POST request",
    })
  }
}

impl std::error::Error for ApqError {}

/// Lowercase hex SHA-256 of `query`.
pub fn sha256_hash(query: &str) -> String {
  const DIGITS: &[u8; 16] = b"0123456789abcdef";
  let digest = Sha256::digest(query.as_bytes());
  let digits = digest.iter().flat_map(|byte| [byte >> 4, byte & 15]);
  digits
    .map(|digit| char::from(DIGITS[usize::from(digit)]))
    .collect()
}

/// Fills an empty `query` from `store` by its `persistedQuery` hash, or checks and caches a
/// full one; requests without the extension pass through unchanged.
pub async fn process(
  mut req: async_graphql::Request,
  store: &dyn PersistedQueryStore,
) -> Result<async_graphql::Request, ApqError> {
  use async_graphql::Value;

  let Some(Value::Object(pq)) = req.extensions.get("persistedQuery") else {
    return Ok(req);
  };

  let version = pq
    .get("version")
    .and_then(|v| match v {
      Value::Number(n) => n.as_u64(),
      _ => None,
    })
    .unwrap_or(1);
  if version != 1 {
    return Err(ApqError::UnsupportedVersion);
  }

  let Some(Value::String(hash)) = pq.get("sha256Hash") else {
    return Ok(req);
  };

  if req.query.is_empty() {
    if let Some(query) = store.get(hash).await {
      req.query = query;
      if req.data.contains_key(&TypeId::of::<OverGet>()) && is_mutation(&mut req) {
        return Err(ApqError::MutationOverGet);
      }
      Ok(req)
    } else {
      Err(ApqError::PersistedQueryNotFound)
    }
  } else {
    let computed = sha256_hash(&req.query);
    if computed == *hash {
      store.put(computed, req.query.clone()).await;
      Ok(req)
    } else {
      Err(ApqError::HashMismatch)
    }
  }
}
