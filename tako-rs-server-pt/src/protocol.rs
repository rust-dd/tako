#[cfg(all(feature = "tls", not(feature = "compio")))]
use std::sync::Arc;

/// What a per-thread listener speaks on every accepted connection.
#[derive(Clone)]
pub(crate) enum Protocol {
  Http1,
  #[cfg(all(feature = "http2", not(feature = "compio")))]
  H2c,
  #[cfg(all(feature = "tls", not(feature = "compio")))]
  Tls(Arc<rustls::ServerConfig>),
}

/// [`Protocol`] as one worker holds it.
#[cfg(not(feature = "compio"))]
pub(crate) enum WorkerProtocol {
  Http1,
  #[cfg(feature = "http2")]
  H2c,
  #[cfg(feature = "tls")]
  Tls(tokio_rustls::TlsAcceptor),
}

#[cfg(not(feature = "compio"))]
impl Protocol {
  // Each worker gets its own config copy so handshakes do not share one reference count.
  pub(crate) fn for_worker(&self) -> WorkerProtocol {
    match self {
      Self::Http1 => WorkerProtocol::Http1,
      #[cfg(feature = "http2")]
      Self::H2c => WorkerProtocol::H2c,
      #[cfg(feature = "tls")]
      Self::Tls(config) => WorkerProtocol::Tls(Arc::new((**config).clone()).into()),
    }
  }
}
