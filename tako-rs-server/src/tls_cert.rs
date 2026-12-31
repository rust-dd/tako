#[cfg(feature = "certificate-compression")]
mod compress;

use std::sync::Arc;

use anyhow::Context;
use rustls::crypto::CryptoProvider;
use rustls::server::ResolvesServerCert;
use rustls::server::WebPkiClientVerifier;
use rustls::sign::CertifiedKey;
use rustls::sign::SingleCertAndKey;

/// mTLS policy: client certificates are verified against the [`rustls::RootCertStore`].
#[derive(Clone)]
#[non_exhaustive]
pub enum ClientAuth {
  /// Verify the client cert if presented; allow connections without one.
  Optional(Arc<rustls::RootCertStore>),
  /// Require a valid client cert; reject the handshake otherwise.
  Required(Arc<rustls::RootCertStore>),
}

impl std::fmt::Debug for ClientAuth {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      ClientAuth::Optional(_) => f.debug_tuple("Optional").field(&"<root_store>").finish(),
      ClientAuth::Required(_) => f.debug_tuple("Required").field(&"<root_store>").finish(),
    }
  }
}

/// Certificate source of a `Tls`, `H3` or `Quic` listener.
#[derive(Clone)]
#[non_exhaustive]
pub enum TlsCert {
  /// Filesystem paths for cert + key PEM files.
  PemPaths {
    /// Path to the PEM-encoded certificate chain.
    cert_path: String,
    /// Path to the PEM-encoded private key.
    key_path: String,
    /// Optional mTLS policy.
    client_auth: Option<ClientAuth>,
  },
  /// In-memory DER chain and key, e.g. from a secret store.
  Der {
    /// DER-encoded certificate chain (leaf first).
    certs: Arc<Vec<rustls::pki_types::CertificateDer<'static>>>,
    /// DER-encoded private key.
    key: Arc<rustls::pki_types::PrivateKeyDer<'static>>,
    /// Optional mTLS policy.
    client_auth: Option<ClientAuth>,
  },
  /// Picks a certificate per handshake: SNI multi-cert serving or hot reload through
  /// [`ReloadableResolver`].
  Resolver {
    /// The resolver used by rustls to pick a cert per handshake.
    resolver: Arc<dyn ResolvesServerCert>,
    /// Optional mTLS policy.
    client_auth: Option<ClientAuth>,
  },
  /// A rustls config used as it is, ALPN and client authentication included.
  Rustls(Arc<rustls::ServerConfig>),
}

impl std::fmt::Debug for TlsCert {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      TlsCert::PemPaths {
        cert_path,
        key_path,
        ..
      } => f
        .debug_struct("PemPaths")
        .field("cert_path", cert_path)
        .field("key_path", key_path)
        .finish_non_exhaustive(),
      TlsCert::Der { client_auth, .. } => f
        .debug_struct("Der")
        .field("client_auth", client_auth)
        .finish_non_exhaustive(),
      TlsCert::Resolver { client_auth, .. } => f
        .debug_struct("Resolver")
        .field("client_auth", client_auth)
        .finish_non_exhaustive(),
      TlsCert::Rustls(config) => f
        .debug_struct("Rustls")
        .field("alpn_protocols", &config.alpn_protocols)
        .finish_non_exhaustive(),
    }
  }
}

impl TlsCert {
  /// PEM certificate chain and key files, read when the server starts.
  pub fn pem_paths(cert: impl Into<String>, key: impl Into<String>) -> Self {
    Self::PemPaths {
      cert_path: cert.into(),
      key_path: key.into(),
      client_auth: None,
    }
  }

  /// In-memory DER chain (leaf first) and key.
  pub fn der(
    certs: Vec<rustls::pki_types::CertificateDer<'static>>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
  ) -> Self {
    Self::Der {
      certs: Arc::new(certs),
      key: Arc::new(key),
      client_auth: None,
    }
  }

  /// Certificate resolver for SNI multi-cert servers or hot reload (see [`ReloadableResolver`]).
  pub fn resolver(resolver: Arc<dyn ResolvesServerCert>) -> Self {
    Self::Resolver {
      resolver,
      client_auth: None,
    }
  }

  /// A prebuilt rustls config; the server uses it unchanged, so its ALPN list decides which
  /// HTTP versions a TLS listener offers.
  pub fn rustls(config: Arc<rustls::ServerConfig>) -> Self {
    Self::Rustls(config)
  }

  /// Replaces the mTLS policy; a [`TlsCert::Rustls`] config keeps its own.
  pub fn with_client_auth(mut self, auth: ClientAuth) -> Self {
    match &mut self {
      TlsCert::PemPaths { client_auth, .. }
      | TlsCert::Der { client_auth, .. }
      | TlsCert::Resolver { client_auth, .. } => *client_auth = Some(auth),
      TlsCert::Rustls(_) => {}
    }
    self
  }
}

/// Certificate resolver whose key can be swapped at runtime; keep the `Arc` passed to
/// [`TlsCert::resolver`] to reload. Each handshake costs one lock-free `Arc` clone.
///
/// # Example
///
/// ```rust,no_run
/// # fn _example() -> anyhow::Result<()> {
/// use std::sync::Arc;
/// use tako_rs_core::router::Router;
/// use tako_rs_server::{Backend, ReloadableResolver, Server, Tls, TlsCert};
///
/// let resolver = Arc::new(ReloadableResolver::from_pem("cert.pem", "key.pem")?);
/// let cert = TlsCert::resolver(resolver.clone());
/// let _server = Server::builder()
///   .thread_per_core(Backend::Tokio)
///   .listen(Tls(cert), "0.0.0.0:8443")
///   .start(Router::new())?;
/// // Later, after a cert rotation:
/// resolver.reload_from_pem("cert.pem", "key.pem")?;
/// # Ok(())
/// # }
/// ```
pub struct ReloadableResolver {
  current: arc_swap::ArcSwap<CertifiedKey>,
}

impl std::fmt::Debug for ReloadableResolver {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ReloadableResolver").finish_non_exhaustive()
  }
}

impl ReloadableResolver {
  /// Loads a certificate chain and key from PEM files.
  pub fn from_pem(cert_path: &str, key_path: &str) -> anyhow::Result<Self> {
    let ck = load_pair(cert_path, key_path)?;
    Ok(Self {
      current: arc_swap::ArcSwap::from_pointee(ck),
    })
  }

  /// Atomically swaps in a key loaded from PEM files; established sessions are unaffected and
  /// new handshakes use it.
  pub fn reload_from_pem(&self, cert_path: &str, key_path: &str) -> anyhow::Result<()> {
    let ck = load_pair(cert_path, key_path)?;
    self.current.store(Arc::new(ck));
    Ok(())
  }

  /// Atomically swaps in a prebuilt [`CertifiedKey`].
  pub fn reload(&self, ck: CertifiedKey) {
    self.current.store(Arc::new(ck));
  }
}

impl ResolvesServerCert for ReloadableResolver {
  fn resolve(&self, _client_hello: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
    Some(self.current.load_full())
  }
}

/// Unlike [`CertifiedKey::new`], this checks that the key belongs to the certificate.
fn load_pair(cert_path: &str, key_path: &str) -> anyhow::Result<CertifiedKey> {
  let certs = tako_rs_core::tls::load_certs(cert_path)?;
  let key = tako_rs_core::tls::load_key(key_path)?;
  CertifiedKey::from_der(certs, key, &*provider()?)
    .map_err(|e| anyhow::anyhow!("cannot use {cert_path} with the key {key_path}: {e}"))
}

/// The provider that the application installed, or else aws-lc-rs, which becomes the process default.
fn provider() -> anyhow::Result<Arc<CryptoProvider>> {
  if CryptoProvider::get_default().is_none() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
  }
  let provider = CryptoProvider::get_default();
  provider
    .cloned()
    .context("no rustls CryptoProvider installed")
}

/// Builds the rustls config a `Tls`, `H3` or `Quic` listener serves with; a [`TlsCert::Rustls`]
/// config comes back unchanged.
pub fn build_rustls_server_config(
  cert: &TlsCert,
  alpn: Vec<Vec<u8>>,
) -> anyhow::Result<Arc<rustls::ServerConfig>> {
  let provider = provider()?;
  let (client_auth, resolver) = match cert {
    TlsCert::Rustls(config) => return Ok(Arc::clone(config)),
    TlsCert::PemPaths {
      cert_path,
      key_path,
      client_auth,
    } => (client_auth, always(load_pair(cert_path, key_path)?)),
    TlsCert::Der {
      certs,
      key,
      client_auth,
    } => {
      let pair = CertifiedKey::from_der(certs.to_vec(), key.clone_key(), &provider)
        .map_err(|e| anyhow::anyhow!("cannot use the DER certificate and key: {e}"))?;
      (client_auth, always(pair))
    }
    TlsCert::Resolver {
      resolver,
      client_auth,
    } => (client_auth, Arc::clone(resolver)),
  };
  let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
    .with_safe_default_protocol_versions()
    .map_err(|e| anyhow::anyhow!("rustls protocol versions: {e}"))?;
  let builder = match client_auth {
    None => builder.with_no_client_auth(),
    Some(auth) => {
      let (ClientAuth::Optional(roots) | ClientAuth::Required(roots)) = auth;
      let verifier = WebPkiClientVerifier::builder_with_provider(Arc::clone(roots), provider);
      let verifier = match auth {
        ClientAuth::Optional(_) => verifier.allow_unauthenticated(),
        ClientAuth::Required(_) => verifier,
      };
      let verifier = verifier
        .build()
        .map_err(|e| anyhow::anyhow!("cannot verify client certificates: {e}"))?;
      builder.with_client_cert_verifier(verifier)
    }
  };
  let mut config = builder.with_cert_resolver(resolver);
  config.alpn_protocols = alpn;
  #[cfg(feature = "certificate-compression")]
  {
    config.cert_compressors = compress::COMPRESSORS.to_vec();
    config.cert_compression_cache = Arc::new(rustls::compress::CompressionCache::Disabled);
  }
  // Session tickets resume on any worker; rustls' default keeps sessions in one locked cache of
  // 256 that every full handshake on every worker writes two of.
  config.ticketer = rustls::crypto::aws_lc_rs::Ticketer::new()
    .map_err(|e| anyhow::anyhow!("rustls ticketer: {e}"))?;
  Ok(Arc::new(config))
}

/// Presents `pair` in every handshake.
fn always(pair: CertifiedKey) -> Arc<dyn ResolvesServerCert> {
  Arc::new(SingleCertAndKey::from(pair))
}
