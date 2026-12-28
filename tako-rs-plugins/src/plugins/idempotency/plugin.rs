use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use http::StatusCode;
use http::header;
use sha2::Digest;
use sha2::Sha256;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::body::collect_up_to;
use tako_rs_core::middleware::IntoMiddleware;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Step;
use tako_rs_core::middleware::Storable;
use tako_rs_core::plugins::TakoPlugin;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::config::Config;
use super::config::IdempotencyBuilder;
use super::detached::Detached;
use super::identity::IdentitySource;
use super::response::cacheable_body;
use super::response::conflict;
use super::response::filter_headers;
use super::response::replay;
use super::store::Lease;
use crate::stores::IdempotencyBegin;
use crate::stores::IdempotencyEntry;
use crate::stores::IdempotencyStore;
use crate::stores::StoreResult;
use crate::stores::memory::MemoryIdempotencyStore;
use crate::stores::runtime;

/// Identity-scoped retries; run authentication and authorization before this layer.
///
/// Use `IntoMiddleware` for explicit per-route ordering. Unknown-length, oversized and
/// trailer-bearing responses pass through uncached. Keep lease TTL above the handler duration.
#[derive(Clone)]
#[doc(alias = "idempotency")]
pub struct IdempotencyPlugin {
  cfg: Config,
  pub(crate) identity_source: IdentitySource,
  pub(crate) store: Arc<dyn IdempotencyStore>,
  janitor_started: Arc<AtomicBool>,
}

impl IdempotencyPlugin {
  pub fn builder() -> IdempotencyBuilder {
    IdempotencyBuilder::new()
  }
  /// Panics on a zero `ttl_secs`, with which no response could be replayed.
  #[track_caller]
  pub fn new(cfg: Config) -> Self {
    assert!(
      cfg.ttl_secs > 0,
      "the idempotency lifetime must not be zero"
    );
    Self {
      cfg,
      identity_source: IdentitySource::default(),
      store: Arc::new(MemoryIdempotencyStore::new()),
      janitor_started: Arc::new(AtomicBool::new(false)),
    }
  }
}

/// An [`IdempotencyPlugin`] ready to answer requests.
pub struct IdempotencyLayer {
  cfg: Arc<Config>,
  store: Arc<dyn IdempotencyStore>,
  identity_source: IdentitySource,
  janitor_started: Arc<AtomicBool>,
}

impl IdempotencyPlugin {
  fn prepare(self) -> IdempotencyLayer {
    IdempotencyLayer {
      cfg: Arc::new(self.cfg),
      store: self.store,
      identity_source: self.identity_source,
      janitor_started: self.janitor_started,
    }
  }
}

impl<M: Mode> TakoPlugin<M> for IdempotencyPlugin
where
  IdempotencyLayer: Storable<M>,
{
  fn name(&self) -> &'static str {
    "IdempotencyPlugin"
  }
  fn setup(&self, router: &Router<M>) -> Result<()> {
    router.wrap(self.clone().prepare());
    Ok(())
  }
}

impl IntoMiddleware for IdempotencyPlugin {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    self.prepare().into_middleware()
  }
}

impl<M: Mode> Storable<M> for IdempotencyPlugin
where
  IdempotencyLayer: Storable<M>,
{
  fn into_step(self) -> Step<M> {
    self.prepare().into_step()
  }
}

impl<M: Mode> Middleware<M> for IdempotencyLayer {
  fn call(&self, request: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    let cfg = self.cfg.clone();
    let store = self.store.clone();
    let identity_source = self.identity_source.clone();
    let janitor_started = self.janitor_started.clone();
    async move {
      if !janitor_started.swap(true, Ordering::Relaxed) {
        runtime::sweep(
          &store,
          Duration::from_secs(cfg.ttl_secs.clamp(5, 3600)),
          |store| Box::pin(async move { store.sweep().await }),
        );
      }
      handle(request, next, cfg, store, &identity_source)
        .await
        .unwrap_or_else(runtime::unavailable)
    }
  }
}

async fn handle<M: Mode>(
  mut request: Request,
  next: Next<M>,
  cfg: Arc<Config>,
  store: Arc<dyn IdempotencyStore>,
  identity_source: &IdentitySource,
) -> StoreResult<Response> {
  if !cfg.methods.contains(request.method()) {
    return Ok(next.run(request).await);
  }
  let key = match request.headers().get(&cfg.header) {
    None => return Ok(next.run(request).await),
    Some(value) => match value.to_str() {
      Ok("") => return Ok(next.run(request).await),
      Ok(key) => key.to_owned(),
      Err(_) => return Ok(StatusCode::BAD_REQUEST.into_response()),
    },
  };
  let Some(cache_key) = identity_source.cache_key(&request, cfg.scope, &key) else {
    return Ok(StatusCode::UNAUTHORIZED.into_response());
  };
  let body = match collect_up_to(&mut request, Some(cfg.max_request_body_bytes)).await {
    Ok(body) => body,
    Err(error) => return Ok(error.into_response()),
  };
  let (parts, _) = request.into_parts();
  let payload_sig = if cfg.verify_payload {
    let mut hash = Sha256::new();
    let target = parts
      .uri
      .path_and_query()
      .map_or(parts.uri.path(), http::uri::PathAndQuery::as_str);
    for bytes in [
      parts.method.as_str().as_bytes(),
      target.as_bytes(),
      parts
        .headers
        .get(header::CONTENT_TYPE)
        .map_or(&[][..], http::HeaderValue::as_bytes),
      &body,
    ] {
      hash.update((bytes.len() as u64).to_be_bytes());
      hash.update(bytes);
    }
    hash.finalize().into()
  } else {
    [0; 32]
  };
  let lease = match store.begin(&cache_key, payload_sig).await? {
    IdempotencyBegin::Acquired(lease) => lease,
    IdempotencyBegin::Existing(entry) => {
      if cfg.verify_payload && entry.payload_sig != payload_sig {
        return Ok(conflict(false));
      }
      if entry.completed {
        return replay(entry);
      }
      if !cfg.coalesce_inflight {
        return Ok(conflict(true));
      }
      return match store
        .wait(
          &cache_key,
          cfg.inflight_wait_timeout_ms.map(Duration::from_millis),
        )
        .await?
      {
        Some(entry) if cfg.verify_payload && entry.payload_sig != payload_sig => {
          Ok(conflict(false))
        }
        Some(entry) if entry.completed => replay(entry),
        _ => Ok(conflict(true)),
      };
    }
  };
  let lease = Lease::new(store, cache_key, lease);
  let request = http::Request::from_parts(parts, TakoBody::from(body));
  let response = next.run(request).await;
  // The handler has run, so a client that leaves now must not keep its response from being stored.
  Ok(Detached::new(finish(lease, response, payload_sig, cfg)).await)
}

/// Stores the response for retries, or releases the lease when they may run the handler again.
async fn finish(
  mut lease: Lease,
  mut response: Response,
  payload_sig: [u8; 32],
  cfg: Arc<Config>,
) -> Response {
  let body = match cacheable_body(&mut response, cfg.max_cached_body_bytes).await {
    Ok(Some(bytes)) => bytes,
    Ok(None) => {
      lease.release().await;
      return response;
    }
    Err(error) => {
      tracing::debug!(%error, "idempotent response body failed");
      return StatusCode::BAD_GATEWAY.into_response();
    }
  };
  let (status, headers) = (response.status(), response.headers());
  let failed = status.is_client_error() || status.is_server_error();
  lease.frees_key = failed && !cfg.cache_error_statuses;
  let ttl = Duration::from_secs(if lease.frees_key { 1 } else { cfg.ttl_secs });
  let entry = || IdempotencyEntry {
    status: status.as_u16(),
    headers: filter_headers(headers),
    body: body.clone(),
    payload_sig,
    completed: true,
  };
  match lease.complete(entry(), ttl).await {
    Ok(()) => lease.frees_key = false,
    Err(error) => {
      tracing::error!(%error, "an idempotent response could not be stored");
      if !lease.frees_key {
        runtime::spawn(lease.complete_later(entry(), ttl));
      }
    }
  }
  response
}
