use std::any::Any;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::FutureExt;
use http::StatusCode;
use http::header::SET_COOKIE;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::IntoMiddleware;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Step;
use tako_rs_core::middleware::Storable;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::cookie::Cookie;
use super::cookie::SameSite;
use super::cookie::extract_cookie_value;
use super::data::Session;
use super::save;
use super::save::Loaded;
use super::save::Saved;
use super::store::SessionStoreHandle;
use super::store::SessionTtl;
use crate::check;
use crate::stores::SessionStore;
use crate::stores::StoreResult;
use crate::stores::memory::MemorySessionStore;
use crate::stores::runtime;

pub(super) struct Config {
  ttl: SessionTtl,
  pub(super) cookie_name: String,
  pub(super) path: String,
  pub(super) domain: Option<String>,
  pub(super) secure: bool,
  pub(super) http_only: bool,
  pub(super) same_site: SameSite,
}

/// Backend failures answer 503 without details. Shared backends compare Unix timestamps for
/// the absolute lifetime, so keep replica clocks in sync.
pub struct SessionMiddleware<S = MemorySessionStore> {
  config: Config,
  store: Arc<S>,
}

impl Default for SessionMiddleware {
  fn default() -> Self {
    Self::new()
  }
}
impl SessionMiddleware {
  /// Configure secure cookies, a one-hour idle TTL, and a 24-hour absolute cap.
  pub fn new() -> Self {
    Self {
      config: Config {
        ttl: SessionTtl::default(),
        cookie_name: "tako_session".into(),
        path: "/".into(),
        domain: None,
        secure: true,
        http_only: true,
        same_site: SameSite::Lax,
      },
      store: Arc::new(MemorySessionStore::new()),
    }
  }
  /// Administrative revocation for the memory backend.
  pub fn handle(&self) -> SessionStoreHandle {
    SessionStoreHandle {
      store: self.store.clone(),
    }
  }
}
impl<S: SessionStore> SessionMiddleware<S> {
  /// Replace the backend. Its clones must refer to the same shared state.
  pub fn store<T: SessionStore>(self, store: T) -> SessionMiddleware<T> {
    SessionMiddleware {
      config: self.config,
      store: Arc::new(store),
    }
  }
  /// Cookie name, default `tako_session`. Panics on one that browsers refuse.
  #[track_caller]
  pub fn cookie_name(mut self, name: &str) -> Self {
    self.config.cookie_name = check::cookie_name(name);
    self
  }
  /// Set idle lifetime without changing the absolute cap. Panics on zero.
  #[track_caller]
  pub fn ttl_secs(self, seconds: u64) -> Self {
    let absolute_secs = self.config.ttl.absolute_secs;
    self.ttl(SessionTtl {
      idle_secs: seconds,
      absolute_secs,
    })
  }
  /// Panics when either lifetime is zero, which would end every session at once.
  #[track_caller]
  pub fn ttl(mut self, ttl: SessionTtl) -> Self {
    let lasts = ttl.idle_secs > 0 && ttl.absolute_secs != Some(0);
    assert!(lasts, "a session's lifetime must not be zero");
    self.config.ttl = ttl;
    self
  }
  /// Cookie path, default `/`. Panics on one that does not start with `/`.
  #[track_caller]
  pub fn path(mut self, path: &str) -> Self {
    self.config.path = check::cookie_path(path);
    self
  }
  /// Panics on anything but a host name.
  #[track_caller]
  pub fn domain(mut self, domain: &str) -> Self {
    self.config.domain = Some(check::cookie_domain(domain));
    self
  }
  /// Cookie `Secure` flag, default true.
  pub fn secure(mut self, secure: bool) -> Self {
    self.config.secure = secure;
    self
  }
  /// Cookie `HttpOnly` flag, default true.
  pub fn http_only(mut self, enabled: bool) -> Self {
    self.config.http_only = enabled;
    self
  }
  /// Cookie `SameSite` policy, default Lax.
  pub fn same_site(mut self, value: SameSite) -> Self {
    self.config.same_site = value;
    self
  }
}

/// A [`SessionMiddleware`] that sweeps its store from its first request on.
pub struct SessionLayer<S>(Arc<Sessions<S>>);

struct Sessions<S> {
  ttl: SessionTtl,
  cookie: Cookie,
  store: Arc<S>,
  started: AtomicBool,
}

impl<S: SessionStore> SessionMiddleware<S> {
  fn prepare(self) -> Sessions<S> {
    Sessions {
      ttl: self.config.ttl,
      cookie: Cookie::new(self.config),
      store: self.store,
      started: AtomicBool::new(false),
    }
  }
}

impl<S: SessionStore> IntoMiddleware for SessionMiddleware<S> {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    SessionLayer(Arc::new(self.prepare())).into_middleware()
  }
}

impl<S: SessionStore, M: Mode> Storable<M> for SessionMiddleware<S>
where
  SessionLayer<S>: Storable<M>,
{
  fn into_step(self) -> Step<M> {
    let sessions = self.prepare();
    if (&*sessions.store as &dyn Any).is::<MemorySessionStore>() {
      Step::hook(InMemory(sessions))
    } else {
      SessionLayer(Arc::new(sessions)).into_step()
    }
  }
}

impl<S: SessionStore, M: Mode> Middleware<M> for SessionLayer<S> {
  fn call(&self, mut request: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    let sessions = Arc::clone(&self.0);
    async move {
      let opened = match sessions.open(&mut request).await {
        Ok(opened) => opened,
        Err(error) => return runtime::unavailable(error),
      };
      let response = next.run(request).await;
      let finished = sessions.finish(opened, response).await;
      finished.unwrap_or_else(runtime::unavailable)
    }
  }
}

/// Sessions in a [`MemorySessionStore`], whose operations are ready on their first poll.
struct InMemory<S>(Sessions<S>);

const NEVER_WAITS: &str = "the in-memory session store never waits";

impl<S: SessionStore, M: Mode> Hook<M> for InMemory<S> {
  type Carry = Opened;

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, request: &mut Request) -> Result<Opened, Response> {
    let opened = self.0.open(request).now_or_never();
    opened.expect(NEVER_WAITS).map_err(runtime::unavailable)
  }

  fn after(&self, opened: Opened, response: Response) -> After<M> {
    let finished = self.0.finish(opened, response).now_or_never();
    let response = finished.expect(NEVER_WAITS);
    After::Ready(response.unwrap_or_else(runtime::unavailable))
  }
}

/// A request's session, and what was stored of it before.
struct Opened {
  session: Session,
  loaded: Option<Loaded>,
}

impl<S: SessionStore> Sessions<S> {
  /// Loads the session that the request's cookie names, or starts an empty one.
  async fn open(&self, request: &mut Request) -> StoreResult<Opened> {
    if !self.started.load(Ordering::Relaxed) && !self.started.swap(true, Ordering::Relaxed) {
      runtime::sweep(
        &self.store,
        Duration::from_secs(self.ttl.idle_secs.clamp(60, 3600)),
        |store| Box::pin(async move { store.sweep().await }),
      );
    }
    let found = match extract_cookie_value(request, &self.cookie.name) {
      Some(id) => save::load(&*self.store, &self.ttl, id).await?,
      None => None,
    };
    let (loaded, values) =
      found.map_or_else(Default::default, |(loaded, values)| (Some(loaded), values));
    let session = Session::new(values);
    request.extensions_mut().insert(session.clone());
    Ok(Opened { session, loaded })
  }

  /// Stores what the request did to its session and sends the cookies.
  async fn finish(&self, opened: Opened, mut response: Response) -> StoreResult<Response> {
    let Opened { session, loaded } = opened;
    let store = &*self.store;
    if session.is_destroyed() {
      if let Some(loaded) = loaded {
        save::remove(store, loaded).await?;
      }
      let cookie = self.cookie.expired()?;
      response.headers_mut().append(SET_COOKIE, cookie);
      return Ok(response);
    }
    let (id, max_age) = match save::save(store, &self.ttl, &session, loaded).await? {
      Saved::As { id, max_age } => (id, max_age),
      Saved::Skipped => return Ok(response),
      Saved::Refused => {
        let reason = "The session was changed by another request";
        return Ok((StatusCode::CONFLICT, reason).into_response());
      }
    };
    let headers = response.headers_mut();
    for cookie in session.take_cookies() {
      headers.append(SET_COOKIE, cookie);
    }
    headers.append(SET_COOKIE, self.cookie.of(&id, max_age)?);
    Ok(response)
  }
}
