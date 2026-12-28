use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use http::HeaderValue;
use http::StatusCode;
use http::header::AUTHORIZATION;
use http::header::WWW_AUTHENTICATE;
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

use super::revocation::Introspection;
use super::revocation::RevocationCheck;
use super::revocation::RevocationList;
use super::verifier::JwtVerifier;
use super::verifier::VerifyConstraints;
use crate::stores::StoreResult;
use crate::stores::runtime::unavailable;

/// Verified claims are inserted into request extensions as `V::Claims`.
pub struct JwtAuth<V: JwtVerifier> {
  verifier: V,
  constraints: Option<VerifyConstraints>,
  revocation: Option<RevocationCheck<V::Claims>>,
  introspect: Option<Introspection>,
  provider: Option<Arc<dyn crate::stores::JwksProvider>>,
}

impl<V: JwtVerifier> JwtAuth<V> {
  pub fn new(verifier: V) -> Self {
    Self {
      verifier,
      constraints: None,
      revocation: None,
      introspect: None,
      provider: None,
    }
  }

  /// Use an asynchronous key provider. The verifier must implement `verify_with_key`.
  pub fn store(mut self, provider: impl crate::stores::JwksProvider) -> Self {
    self.provider = Some(Arc::new(provider));
    self
  }

  pub fn constraints(mut self, c: VerifyConstraints) -> Self {
    self.constraints = Some(c);
    self
  }

  /// Checked after signature verification; `extractor` returns the revocation key, typically
  /// the `jti` claim. A list that fails answers `503`.
  pub fn revocation<R, F>(mut self, list: R, extractor: F) -> Self
  where
    R: RevocationList,
    F: Fn(&V::Claims) -> Option<String> + Send + Sync + 'static,
  {
    self.revocation = Some(RevocationCheck {
      list: Box::new(list),
      key: Box::new(extractor),
    });
    self
  }

  /// Called with the token after every successful local verification, so caching belongs in the
  /// callback. `Ok(false)` answers `401`, and an error `503`, so that an issuer that cannot be
  /// reached logs nobody out.
  pub fn introspect<F, Fut>(mut self, f: F) -> Self
  where
    F: Fn(&str) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = StoreResult<bool>> + Send + 'static,
  {
    self.introspect = Some(Arc::new(move |t: &str| Box::pin(f(t))));
    self
  }
}

/// A [`JwtAuth`] whose verifier already carries its constraints.
struct Checks<V: JwtVerifier> {
  verifier: V,
  constraints: VerifyConstraints,
  revocation: Option<RevocationCheck<V::Claims>>,
}

impl<V: JwtVerifier> Checks<V> {
  /// Decides on a token whose signature was checked, and gives its claims to the request.
  #[allow(clippy::result_large_err, reason = "the answer is moved once")]
  fn admit(&self, claims: Option<V::Claims>, req: &mut Request) -> Result<(), Response> {
    let Some(claims) = claims else {
      return Err(unauthorized("Invalid token"));
    };
    if let Err(e) = (self.verifier).validate_constraints(&claims, &self.constraints) {
      tracing::debug!(error = %e, "JWT constraints rejected");
      return Err(unauthorized("Invalid token"));
    }
    if let Some(RevocationCheck { list, key }) = &self.revocation
      && let Some(jti) = key(&claims)
      && list.is_revoked(&jti).map_err(unavailable)?
    {
      return Err(unauthorized("token revoked"));
    }
    req.extensions_mut().insert(claims);
    Ok(())
  }
}

fn bearer(header: &HeaderValue) -> Option<&str> {
  let (scheme, token) = header.to_str().ok()?.split_once(' ')?;
  scheme.eq_ignore_ascii_case("Bearer").then(|| token.trim())
}

fn missing() -> Response {
  unauthorized("Missing or invalid Authorization header")
}

fn unauthorized(body: &'static str) -> Response {
  let challenge = [(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))];
  (StatusCode::UNAUTHORIZED, challenge, body).into_response()
}

impl<M: Mode, V: JwtVerifier> Hook<M> for Checks<V> {
  type Carry = ();

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, req: &mut Request) -> Result<(), Response> {
    let token = req.headers().get(AUTHORIZATION).and_then(bearer);
    let claims = super::rotation::verify_static(&self.verifier, token.ok_or_else(missing)?);
    self.admit(claims, req)
  }

  fn after(&self, (): (), response: Response) -> After<M> {
    After::Ready(response)
  }
}

/// The checks when some of them wait: for a key provider, or for an introspection.
struct Waiting<V: JwtVerifier> {
  checks: Checks<V>,
  provider: Option<Arc<dyn crate::stores::JwksProvider>>,
  introspect: Option<Introspection>,
}

pub struct JwtLayer<V: JwtVerifier>(Arc<Waiting<V>>);

impl<V: JwtVerifier> JwtAuth<V> {
  fn prepare(self) -> Waiting<V> {
    let verifier = match &self.constraints {
      Some(constraints) => self.verifier.with_constraints(constraints),
      None => self.verifier,
    };
    Waiting {
      checks: Checks {
        verifier,
        constraints: self.constraints.unwrap_or_default(),
        revocation: self.revocation,
      },
      provider: self.provider,
      introspect: self.introspect,
    }
  }
}

impl<V: JwtVerifier> IntoMiddleware for JwtAuth<V> {
  fn into_middleware(
    self,
  ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
  + Clone
  + Send
  + Sync
  + 'static {
    JwtLayer(Arc::new(self.prepare())).into_middleware()
  }
}

impl<V: JwtVerifier, M: Mode> Storable<M> for JwtAuth<V>
where
  JwtLayer<V>: Storable<M>,
{
  fn into_step(self) -> Step<M> {
    let layer = self.prepare();
    if layer.provider.is_none() && layer.introspect.is_none() {
      Step::hook(layer.checks)
    } else {
      JwtLayer(Arc::new(layer)).into_step()
    }
  }
}

impl<V: JwtVerifier, M: Mode> Middleware<M> for JwtLayer<V> {
  fn call(&self, mut req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    let layer = Arc::clone(&self.0);
    async move {
      let header = req.headers().get(AUTHORIZATION).cloned();
      let Some(token) = header.as_ref().and_then(bearer) else {
        return missing();
      };
      let provider = layer.provider.as_deref();
      let claims = match super::rotation::verify(&layer.checks.verifier, token, provider).await {
        Ok(claims) => claims,
        Err(error) => return unavailable(error),
      };
      if let Err(answer) = layer.checks.admit(claims, &mut req) {
        return answer;
      }
      if let Some(introspect) = &layer.introspect {
        match introspect(token).await {
          Ok(true) => {}
          Ok(false) => return unauthorized("token introspection failed"),
          Err(error) => return unavailable(error),
        }
      }
      next.run(req).await
    }
  }
}
