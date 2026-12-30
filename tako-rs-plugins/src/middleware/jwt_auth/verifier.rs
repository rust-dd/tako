use std::fmt;

pub trait JwtVerifier: Send + Sync + Clone + 'static {
  /// Decoded claims inserted into request extensions.
  type Claims: Send + Sync + Clone + 'static;
  type Error: fmt::Display;

  /// `token` comes without the `Bearer ` prefix.
  fn verify(&self, token: &str) -> Result<Self::Claims, Self::Error>;

  /// Verify against a provider-supplied key, including an explicit algorithm allow-list.
  /// The default does not support external keys and returns `None`, which fails closed.
  fn verify_with_key(
    &self,
    _token: &str,
    _key: &crate::stores::VerificationKey,
  ) -> Option<Result<Self::Claims, Self::Error>> {
    None
  }

  /// Configure constraints before signature and time validation.
  /// The default returns a clone; unsupported constraints fail in `validate_constraints`.
  fn with_constraints(&self, _constraints: &VerifyConstraints) -> Self {
    self.clone()
  }

  /// Enforce middleware constraints. Non-default constraints fail closed by default.
  fn validate_constraints(
    &self,
    _claims: &Self::Claims,
    constraints: &VerifyConstraints,
  ) -> Result<(), ConstraintsNotSupported> {
    if constraints.issuer.is_some()
      || constraints.audience.is_some()
      || constraints.leeway_secs != 0
    {
      Err(ConstraintsNotSupported {
        reason: "this JwtVerifier does not override `validate_constraints`; \
                 configure constraints on the verifier itself or implement \
                 `validate_constraints` on your custom verifier",
      })
    } else {
      Ok(())
    }
  }
}

/// The verifier cannot enforce the requested [`VerifyConstraints`]; the middleware answers 401.
#[derive(Debug, Clone)]
pub struct ConstraintsNotSupported {
  /// Diagnostic logged when verification is rejected.
  pub reason: &'static str,
}

impl fmt::Display for ConstraintsNotSupported {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "constraints not enforceable: {}", self.reason)
  }
}

/// Optional global verification constraints applied on top of the verifier.
#[derive(Default, Clone)]
#[non_exhaustive]
pub struct VerifyConstraints {
  /// Required issuer (`iss` claim).
  pub issuer: Option<String>,
  /// Required audience (`aud` claim).
  pub audience: Option<String>,
  /// Allowed clock skew in seconds.
  pub leeway_secs: u64,
}

impl VerifyConstraints {
  #[must_use]
  pub fn issuer(mut self, issuer: impl Into<String>) -> Self {
    self.issuer = Some(issuer.into());
    self
  }

  #[must_use]
  pub fn audience(mut self, audience: impl Into<String>) -> Self {
    self.audience = Some(audience.into());
    self
  }

  #[must_use]
  pub fn leeway_secs(mut self, seconds: u64) -> Self {
    self.leeway_secs = seconds;
    self
  }
}
