use http::HeaderValue;
use http::StatusCode;
use http::header::SET_COOKIE;
use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Step;
use tako_rs_core::middleware::Storable;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::config::Csrf;
use super::stored::StoredCsrf;
use super::token::build_cookie;
use super::token::generate_csrf_token;
use super::token::is_unsafe_method;
use super::token::origin_trusted;
use super::token::path_is_exempt;
use super::token::sets;
use crate::middleware::session::Session;
use crate::middleware::session::extract_cookie_value;

/// The double-submit cookie scheme, which never waits.
struct CookieCsrf(Csrf);

/// What a request leaves for its response's cookie.
struct Passed {
  session: Option<Session>,
  has_cookie: bool,
}

impl CookieCsrf {
  fn verify(
    &self,
    req: &Request,
    session: Option<&Session>,
    cookie: Option<&str>,
  ) -> Result<(), &'static str> {
    let config = &self.0;
    // Without a session, a stolen cookie echoed into the header would pass. Fail closed.
    if config.bind_to_session && session.is_none() {
      return Err("CSRF: session required for token binding");
    }
    let header = (req.headers())
      .get(&config.header_name)
      .and_then(|value| value.to_str().ok());
    let submitted_twice = cookie.is_some() && cookie == header;
    // A session without a token fails, otherwise a replayed stolen pair would pass.
    let in_step = !config.bind_to_session
      || session
        .and_then(|session| session.get::<String>(&config.session_key))
        .is_some_and(|token| Some(&*token) == cookie);
    if (submitted_twice && in_step) || origin_trusted(req, &config.trusted_origins) {
      Ok(())
    } else {
      Err("CSRF token mismatch")
    }
  }
}

impl<M: Mode> Hook<M> for CookieCsrf {
  type Carry = Passed;

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<Passed, Response> {
    let config = &self.0;
    let session = req.extensions().get::<Session>();
    let cookie = extract_cookie_value(req, &config.cookie_name).filter(|token| !token.is_empty());
    if is_unsafe_method(req.method()) && !path_is_exempt(req.uri().path(), &config.exempt_paths) {
      (self.verify(req, session, cookie))
        .map_err(|why| (StatusCode::FORBIDDEN, why).into_response())?;
    }
    Ok(Passed {
      session: session.cloned(),
      has_cookie: cookie.is_some(),
    })
  }

  fn after(&self, passed: Passed, mut response: Response) -> After<M> {
    let config = &self.0;
    // A pair stolen before a login must not work with the session's new id.
    let rotated = (passed.session.as_ref()).is_some_and(Session::rotation_requested);
    let session = passed.session.filter(|_| config.bind_to_session);
    let keeps_cookie = session.is_none() && passed.has_cookie && !rotated;
    let mut lines = response.headers().get_all(SET_COOKIE).iter();
    if keeps_cookie || lines.any(|line| sets(line, &config.cookie_name)) {
      return After::Ready(response);
    }
    let token = (session.as_ref())
      .and_then(|session| session.get::<String>(&config.session_key))
      .filter(|_| !rotated)
      .unwrap_or_else(|| {
        let token = generate_csrf_token();
        if let Some(session) = &session {
          session.set_relaxed(&config.session_key, &token);
        }
        token
      });
    let cookie = build_cookie(&config.cookie_name, &token, config.secure, config.same_site);
    if let Ok(cookie) = HeaderValue::try_from(cookie) {
      match session {
        Some(session) => session.defer_cookie(&config.session_key, cookie),
        None => {
          response.headers_mut().append(SET_COOKIE, cookie);
        }
      }
    }
    After::Ready(response)
  }
}

/// The scheme with tokens in a store, which a request waits for.
pub struct CsrfLayer(StoredCsrf);

impl<M: Mode> Middleware<M> for CsrfLayer {
  async fn call(&self, req: Request, next: Next<M>) -> Response {
    let response = self.0.handle(req, next).await;
    response.unwrap_or_else(crate::stores::runtime::unavailable)
  }
}

impl<M: Mode> Storable<M> for Csrf
where
  CsrfLayer: Storable<M>,
{
  fn into_step(mut self) -> Step<M> {
    self.check();
    match self.store.take() {
      Some(store) => CsrfLayer(StoredCsrf::new(self, store)).into_step(),
      None => Step::hook(CookieCsrf(self)),
    }
  }
}
