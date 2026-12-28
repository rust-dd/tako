use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use http::StatusCode;
use http::header::AUTHORIZATION;
use tako_rs_core::middleware::IntoMiddleware;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::middleware::Storable;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::BoxMiddleware;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

use super::revocation::IntrospectionFn;
use super::revocation::RevocationCheck;
use super::revocation::RevocationList;
use super::verifier::JwtVerifier;
use super::verifier::VerifyConstraints;

/// Verified claims are inserted into request extensions as `V::Claims`.
pub struct JwtAuth<V: JwtVerifier> {
  verifier: V,
  constraints: Option<VerifyConstraints>,
  revocation: Option<RevocationCheck<V::Claims>>,
  introspect: Option<IntrospectionFn>,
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
  /// the `jti` claim.
  pub fn revocation<R, F>(mut self, list: R, extractor: F) -> Self
  where
    R: RevocationList,
    F: Fn(&V::Claims) -> Option<String> + Send + Sync + 'static,
  {
    self.revocation = Some((Arc::new(list), Arc::new(extractor)));
    self
  }

  /// Called after every successful local verification, so caching belongs in the callback.
  pub fn introspect<F, Fut>(mut self, f: F) -> Self
  where
    F: Fn(&str) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = bool> + Send + 'static,
  {
    self.introspect = Some(Arc::new(move |t: &str| Box::pin(f(t))));
    self
  }
}

/// A [`JwtAuth`] whose verifier already carries its constraints.
pub struct JwtLayer<V: JwtVerifier> {
  verifier: V,
  provider: Option<Arc<dyn crate::stores::JwksProvider>>,
  constraints: Arc<VerifyConstraints>,
  revocation: Option<RevocationCheck<V::Claims>>,
  introspect: Option<IntrospectionFn>,
}

impl<V: JwtVerifier> JwtAuth<V> {
  fn prepare(self) -> JwtLayer<V> {
    JwtLayer {
      verifier: self.constraints.as_ref().map_or_else(
        || self.verifier.clone(),
        |constraints| self.verifier.with_constraints(constraints),
      ),
      provider: self.provider,
      constraints: Arc::new(self.constraints.unwrap_or_default()),
      revocation: self.revocation,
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
    self.prepare().into_middleware()
  }
}

impl<V: JwtVerifier, M: Mode> Storable<M> for JwtAuth<V>
where
  JwtLayer<V>: Storable<M>,
{
  fn into_boxed(self) -> BoxMiddleware<M> {
    self.prepare().into_boxed()
  }
}

impl<V: JwtVerifier, M: Mode> Middleware<M> for JwtLayer<V> {
  fn call(&self, mut req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    let verifier = self.verifier.clone();
    let provider = self.provider.clone();
    let constraints = self.constraints.clone();
    let revocation = self.revocation.clone();
    let introspect = self.introspect.clone();
    async move {
      let token = match req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
        .map(|(_, rest)| rest.trim())
      {
        Some(t) => t.to_string(),
        None => {
          return (
            StatusCode::UNAUTHORIZED,
            "Missing or invalid Authorization header",
          )
            .into_response();
        }
      };

      let claims = match super::rotation::verify(&verifier, &token, provider.as_deref()).await {
        Ok(Some(claims)) => claims,
        Ok(None) => return unauthorized(),
        Err(error) => return crate::stores::runtime::unavailable(error),
      };

      if let Err(e) = verifier.validate_constraints(&claims, &constraints) {
        tracing::debug!(error = %e, "JWT constraints rejected");
        return unauthorized();
      }

      if let Some((list, extractor)) = revocation.as_ref()
        && let Some(jti) = extractor(&claims)
        && list.is_revoked(&jti)
      {
        return (StatusCode::UNAUTHORIZED, "token revoked").into_response();
      }

      if let Some(introspect) = introspect.as_ref()
        && !introspect(&token).await
      {
        return (StatusCode::UNAUTHORIZED, "token introspection failed").into_response();
      }

      req.extensions_mut().insert(claims);
      next.run(req).await.into_response()
    }
  }
}

fn unauthorized() -> Response {
  http::Response::builder()
    .status(StatusCode::UNAUTHORIZED)
    .header(http::header::WWW_AUTHENTICATE, "Bearer")
    .body(tako_rs_core::body::TakoBody::from("Invalid token"))
    .expect("valid JWT rejection")
}
