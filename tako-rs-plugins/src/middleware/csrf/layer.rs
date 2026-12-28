use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use http::HeaderName;
use http::StatusCode;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::IntoMiddleware;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Step;
use tako_rs_core::middleware::Storable;
use tako_rs_core::middleware::from_hook;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::config::Csrf;
use super::cookie::ensure_csrf_cookie;
use super::cookie::req_session_token;
use super::stored::StoredCsrf;
use super::token::is_unsafe_method;
use super::token::origin_trusted;
use super::token::path_is_exempt;
use crate::middleware::session::Session;
use crate::middleware::session::extract_cookie_value;

/// The double-submit cookie scheme, which never waits.
struct CookieCsrf {
  config: Csrf,
  /// `None` for a name no request can send.
  header: Option<HeaderName>,
}

/// What a request leaves for its response's cookie.
enum Passed {
  /// A safe method or an exempt path: the handler may pin the token.
  Unchecked(Option<Session>),
  Verified(Box<(Option<Session>, Option<String>)>),
}

impl Csrf {
  fn cookie_scheme(self) -> CookieCsrf {
    CookieCsrf {
      header: self.header_name.parse::<HeaderName>().ok(),
      config: self,
    }
  }
}

impl CookieCsrf {
  /// The token of the session, or else of the cookie, when the request may go on; else why not.
  fn verify(
    &self,
    req: &Request,
    session: Option<&Session>,
  ) -> Result<Option<String>, &'static str> {
    let config = &self.config;
    // Without a session, a stolen cookie echoed into the header would pass. Fail closed.
    if config.bind_to_session && session.is_none() {
      return Err("CSRF: session required for token binding");
    }
    let cookie = extract_cookie_value(req, &config.cookie_name);
    let header = (self.header.as_ref())
      .and_then(|name| req.headers().get(name))
      .and_then(|value| value.to_str().ok());
    let in_session = session.and_then(|session| session.get::<String>(&config.session_key));

    let submitted_twice = cookie.is_some_and(|token| !token.is_empty()) && cookie == header;
    // Bound mode accepts only a session token equal to the cookie; an unseeded session
    // fails, otherwise a replayed stolen pair would pass.
    let in_step = match (in_session.as_deref(), cookie) {
      (Some(session), Some(cookie)) => session == cookie,
      (None, _) => !config.bind_to_session,
      _ => false,
    };
    if (submitted_twice && in_step) || origin_trusted(req, &config.trusted_origins) {
      Ok(in_session.or_else(|| cookie.map(str::to_owned)))
    } else {
      Err("CSRF token mismatch")
    }
  }
}

impl<M: Mode> Hook<M> for CookieCsrf {
  type Carry = Passed;

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<Passed, Response> {
    let session = req.extensions().get::<Session>();
    if !is_unsafe_method(req.method())
      || path_is_exempt(req.uri().path(), &self.config.exempt_paths)
    {
      return Ok(Passed::Unchecked(session.cloned()));
    }
    match self.verify(req, session) {
      Ok(token) => Ok(Passed::Verified(Box::new((session.cloned(), token)))),
      Err(why) => Err((StatusCode::FORBIDDEN, why).into_response()),
    }
  }

  fn after(&self, passed: Passed, mut response: Response) -> After<M> {
    let (session, token) = match passed {
      Passed::Unchecked(session) => (session, req_session_token(&response)),
      Passed::Verified(verified) => *verified,
    };
    // After `Session::rotate()` mint a fresh token so a pair stolen before a privilege
    // change cannot be used against the new session id.
    let rotated = session.as_ref().is_some_and(Session::rotation_requested);
    ensure_csrf_cookie(
      &mut response,
      &self.config,
      token.filter(|_| !rotated),
      session.as_ref(),
    );
    After::Ready(response)
  }
}

/// The scheme with tokens in a store, which a request waits for.
pub struct CsrfLayer(Arc<StoredCsrf>);

impl<M: Mode> Middleware<M> for CsrfLayer {
  fn call(&self, req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    let stored = Arc::clone(&self.0);
    async move {
      let response = stored.handle(req, next).await;
      response.unwrap_or_else(crate::stores::runtime::unavailable)
    }
  }
}

impl<M: Mode> Storable<M> for Csrf
where
  CsrfLayer: Storable<M>,
{
  fn into_step(self) -> Step<M> {
    match StoredCsrf::from_config(&self) {
      Some(stored) => CsrfLayer(Arc::new(stored)).into_step(),
      None => Step::hook(self.cookie_scheme()),
    }
  }
}

impl IntoMiddleware for Csrf {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    let stored = StoredCsrf::from_config(&self);
    let stored = stored.map(|stored| CsrfLayer(Arc::new(stored)).into_middleware());
    let cookie = from_hook(self.cookie_scheme());
    move |req, next| match &stored {
      Some(stored) => stored(req, next),
      None => cookie(req, next),
    }
  }
}
