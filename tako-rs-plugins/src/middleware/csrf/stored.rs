use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use http::StatusCode;
use http::header;
use tako_rs_core::middleware::Next;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::config::Csrf;
use super::token::build_cookie;
use super::token::is_unsafe_method;
use super::token::origin_trusted;
use super::token::path_is_exempt;
use super::token::sets;
use crate::middleware::session::Session;
use crate::middleware::session::extract_cookie_value;
use crate::stores::CsrfTokenStore;
use crate::stores::StoreResult;
use crate::stores::runtime;

pub(crate) struct StoredCsrf {
  config: Csrf,
  backend: Arc<dyn CsrfTokenStore>,
  identity_key: String,
  started: AtomicBool,
}

impl StoredCsrf {
  pub(crate) fn new(config: Csrf, backend: Arc<dyn CsrfTokenStore>) -> Self {
    Self {
      identity_key: format!("{}_store_identity", config.session_key),
      config,
      backend,
      started: AtomicBool::new(false),
    }
  }

  pub(crate) async fn handle<M: Mode>(
    &self,
    request: Request,
    next: Next<M>,
  ) -> StoreResult<Response> {
    let config = &self.config;
    let Some(session) = request.extensions().get::<Session>().cloned() else {
      return Ok(
        (
          StatusCode::FORBIDDEN,
          "CSRF: session required for token storage",
        )
          .into_response(),
      );
    };
    if !self.started.swap(true, Ordering::Relaxed) {
      runtime::sweep(&self.backend, Duration::from_secs(150), |backend| {
        Box::pin(async move { backend.sweep().await })
      });
    }
    let identity = session.get::<String>(&self.identity_key);
    let exempt = path_is_exempt(request.uri().path(), &config.exempt_paths);
    if is_unsafe_method(request.method()) && !exempt {
      let candidate = request
        .headers()
        .get(&config.header_name)
        .and_then(|value| value.to_str().ok());
      let cookie = extract_cookie_value(&request, &config.cookie_name);
      let candidate =
        candidate.filter(|candidate| !candidate.is_empty() && Some(*candidate) == cookie);
      let verified = match (&identity, candidate) {
        (Some(identity), Some(candidate)) => {
          let backend = &self.backend;
          backend
            .validate(identity, candidate, config.single_use)
            .await?
        }
        _ => false,
      };
      if !verified && !origin_trusted(&request, &config.trusted_origins) {
        return Ok((StatusCode::FORBIDDEN, "CSRF token invalid").into_response());
      }
    }
    let mut response = next.run(request).await;
    if session.is_destroyed() {
      return Ok(response);
    }
    // An identity and its first token are stored together, so requests that both start one
    // cannot mix them.
    let (identity, current) = match identity.filter(|_| !session.rotation_requested()) {
      Some(identity) => (identity, session.get::<String>(&config.session_key)),
      None => (uuid::Uuid::new_v4().simple().to_string(), None),
    };
    let token = match current {
      Some(token) if self.backend.validate(&identity, &token, false).await? => token,
      _ => self.backend.issue(&identity, config.token_ttl).await?,
    };
    session.set_relaxed(&self.identity_key, &identity);
    session.set_relaxed(&config.session_key, &token);
    let lines = response.headers().get_all(header::SET_COOKIE).iter();
    let others = lines.filter(|line| !sets(line, &config.cookie_name));
    let others = others.cloned().collect::<Vec<_>>();
    response.headers_mut().remove(header::SET_COOKIE);
    for line in others {
      response.headers_mut().append(header::SET_COOKIE, line);
    }
    let cookie = build_cookie(&config.cookie_name, &token, config.secure, config.same_site);
    session.defer_cookie(&config.session_key, cookie.parse()?);
    Ok(response)
  }
}
