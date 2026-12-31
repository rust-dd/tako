use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use ::jwt_simple::prelude::*;
use scc::HashIndex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tako_rs_core::types::BuildHasher;

#[derive(Clone)]
#[non_exhaustive]
pub enum AnyVerifyKey {
  HS256(Arc<HS256Key>),
  HS384(Arc<HS384Key>),
  HS512(Arc<HS512Key>),
  Blake2b(Arc<Blake2bKey>),
  RS256(Arc<RS256PublicKey>),
  RS384(Arc<RS384PublicKey>),
  RS512(Arc<RS512PublicKey>),
  PS256(Arc<PS256PublicKey>),
  PS384(Arc<PS384PublicKey>),
  PS512(Arc<PS512PublicKey>),
  ES256(Arc<ES256PublicKey>),
  ES256K(Arc<ES256kPublicKey>),
  ES384(Arc<ES384PublicKey>),
  EdDSA(Arc<Ed25519PublicKey>),
}

impl AnyVerifyKey {
  pub fn alg_id(&self) -> &'static str {
    match self {
      Self::HS256(_) => "HS256",
      Self::HS384(_) => "HS384",
      Self::HS512(_) => "HS512",
      Self::Blake2b(_) => "BLAKE2B",
      Self::RS256(_) => "RS256",
      Self::RS384(_) => "RS384",
      Self::RS512(_) => "RS512",
      Self::PS256(_) => "PS256",
      Self::PS384(_) => "PS384",
      Self::PS512(_) => "PS512",
      Self::ES256(_) => "ES256",
      Self::ES256K(_) => "ES256K",
      Self::ES384(_) => "ES384",
      Self::EdDSA(_) => "EdDSA",
    }
  }

  fn verify_token<C>(
    &self,
    token: &str,
    opts: VerificationOptions,
  ) -> Result<JWTClaims<C>, ::jwt_simple::Error>
  where
    C: Serialize + DeserializeOwned,
  {
    let opts = Some(opts);
    match self {
      Self::HS256(k) => k.verify_token::<C>(token, opts),
      Self::HS384(k) => k.verify_token::<C>(token, opts),
      Self::HS512(k) => k.verify_token::<C>(token, opts),
      Self::Blake2b(k) => k.verify_token::<C>(token, opts),
      Self::RS256(k) => k.verify_token::<C>(token, opts),
      Self::RS384(k) => k.verify_token::<C>(token, opts),
      Self::RS512(k) => k.verify_token::<C>(token, opts),
      Self::PS256(k) => k.verify_token::<C>(token, opts),
      Self::PS384(k) => k.verify_token::<C>(token, opts),
      Self::PS512(k) => k.verify_token::<C>(token, opts),
      Self::ES256(k) => k.verify_token::<C>(token, opts),
      Self::ES256K(k) => k.verify_token::<C>(token, opts),
      Self::ES384(k) => k.verify_token::<C>(token, opts),
      Self::EdDSA(k) => k.verify_token::<C>(token, opts),
    }
  }
}

#[derive(Default)]
struct KeysByKid {
  keys: HashIndex<String, AnyVerifyKey, BuildHasher>,
  /// A key was ever added.
  used: AtomicBool,
}

/// Selects the key by a known header `kid`, else by algorithm; [`Self::rotate_key`] swaps kid
/// keys at runtime without a restart.
pub struct MultiKeyVerifier<C> {
  allowed_algorithms: Arc<HashSet<String>>,
  keys_by_alg: HashMap<String, AnyVerifyKey, BuildHasher>,
  keys_by_kid: Arc<KeysByKid>,
  constraints: Arc<super::VerifyConstraints>,
  _phantom: std::marker::PhantomData<C>,
}

impl<C> Clone for MultiKeyVerifier<C> {
  fn clone(&self) -> Self {
    Self {
      keys_by_alg: self.keys_by_alg.clone(),
      allowed_algorithms: self.allowed_algorithms.clone(),
      keys_by_kid: self.keys_by_kid.clone(),
      constraints: self.constraints.clone(),
      _phantom: std::marker::PhantomData,
    }
  }
}

impl<C> MultiKeyVerifier<C> {
  /// Takes each key with the algorithm it verifies, such as `HS256`.
  pub fn new<K: Into<String>>(keys: impl IntoIterator<Item = (K, AnyVerifyKey)>) -> Self {
    let keys_by_alg = (keys.into_iter())
      .map(|(alg, key)| (alg.into(), key))
      .collect::<HashMap<_, _, _>>();
    Self {
      allowed_algorithms: Arc::new(keys_by_alg.keys().cloned().collect()),
      keys_by_alg,
      keys_by_kid: Arc::default(),
      constraints: Arc::new(super::VerifyConstraints::default()),
      _phantom: std::marker::PhantomData,
    }
  }

  /// Allow these algorithms for externally supplied keys. Defaults to the static key algorithms.
  pub fn allowed_algorithms(mut self, algorithms: impl IntoIterator<Item = &'static str>) -> Self {
    self.allowed_algorithms = Arc::new(algorithms.into_iter().map(str::to_owned).collect());
    self
  }

  /// Adds or replaces the key for `kid`.
  pub fn rotate_key(&self, kid: impl Into<String>, key: AnyVerifyKey) {
    let entry = self.keys_by_kid.keys.entry_sync(kid.into());
    match entry {
      scc::hash_index::Entry::Occupied(mut old) => old.update(key),
      scc::hash_index::Entry::Vacant(free) => drop(free.insert_entry(key)),
    }
    self.keys_by_kid.used.store(true, Ordering::Release);
  }

  pub fn revoke_kid(&self, kid: &str) {
    self.keys_by_kid.keys.remove_sync(kid);
  }

  pub fn constraints(mut self, c: super::VerifyConstraints) -> Self {
    self.constraints = Arc::new(c);
    self
  }
}

impl<C> MultiKeyVerifier<C>
where
  C: Serialize + DeserializeOwned,
{
  /// Checks the issuer and audience here: the crate's options take them as sets, which each
  /// call would have to build.
  fn check(&self, token: &str, key: &AnyVerifyKey) -> Result<JWTClaims<C>, String> {
    let leeway = ::jwt_simple::prelude::Duration::from_secs(self.constraints.leeway_secs);
    let options = VerificationOptions {
      time_tolerance: Some(leeway),
      ..Default::default()
    };
    let claims = key
      .verify_token::<C>(token, options)
      .map_err(|error| error.to_string())?;
    meets(&claims, &self.constraints).map_err(str::to_owned)?;
    Ok(claims)
  }
}

/// Whether `claims` name the issuer and audience `constraints` ask for.
fn meets<C>(
  claims: &JWTClaims<C>,
  constraints: &super::VerifyConstraints,
) -> Result<(), &'static str> {
  if let Some(expected) = &constraints.issuer
    && claims.issuer.as_deref() != Some(expected.as_str())
  {
    return Err("issuer mismatch");
  }
  if let Some(expected) = &constraints.audience
    && !match &claims.audiences {
      Some(Audiences::AsString(audience)) => audience == expected,
      Some(Audiences::AsSet(audiences)) => audiences.contains(expected),
      None => false,
    }
  {
    return Err("audience mismatch");
  }
  Ok(())
}

impl<C> super::JwtVerifier for MultiKeyVerifier<C>
where
  C: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
{
  type Claims = JWTClaims<C>;
  type Error = String;

  fn verify(&self, token: &str) -> Result<Self::Claims, Self::Error> {
    // The check refuses a token of another algorithm, so with one key nothing has to be chosen.
    if self.keys_by_alg.len() == 1
      && !self.keys_by_kid.used.load(Ordering::Acquire)
      && let Some(key) = self.keys_by_alg.values().next()
    {
      return self.check(token, key);
    }
    let meta = ::jwt_simple::token::Token::decode_metadata(token)
      .map_err(|e| format!("Cannot decode JWT header: {e}"))?;
    let by_kid =
      (meta.key_id()).and_then(|kid| self.keys_by_kid.keys.peek_with(kid, |_, key| key.clone()));
    let alg = meta.algorithm();
    let key = by_kid
      .as_ref()
      .or_else(|| self.keys_by_alg.get(alg))
      .ok_or_else(|| format!("Algorithm {alg} not allowed"))?;
    self.check(token, key)
  }

  fn verify_with_key(
    &self,
    token: &str,
    key: &crate::stores::VerificationKey,
  ) -> Option<Result<Self::Claims, Self::Error>> {
    Some((|| {
      let metadata =
        ::jwt_simple::token::Token::decode_metadata(token).map_err(|error| error.to_string())?;
      let algorithm = metadata.algorithm();
      if algorithm != key.algorithm() || !self.allowed_algorithms.contains(algorithm) {
        return Err("algorithm not allowed".into());
      }
      let key = key.decoded(|bytes| super::provider_key::decode(algorithm, bytes))?;
      self.check(token, &key)
    })())
  }

  fn with_constraints(&self, constraints: &super::VerifyConstraints) -> Self {
    self.clone().constraints(constraints.clone())
  }

  fn validate_constraints(
    &self,
    claims: &Self::Claims,
    constraints: &super::VerifyConstraints,
  ) -> Result<(), super::ConstraintsNotSupported> {
    meets(claims, constraints).map_err(|reason| super::ConstraintsNotSupported { reason })
  }
}
