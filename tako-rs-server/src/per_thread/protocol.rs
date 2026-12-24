#[cfg(feature = "tls")]
use std::sync::Arc;

#[cfg(all(feature = "tls", feature = "compio"))]
type TlsAcceptor = compio::tls::TlsAcceptor;
#[cfg(all(feature = "tls", not(feature = "compio")))]
type TlsAcceptor = tokio_rustls::TlsAcceptor;

/// What a per-thread listener speaks on every accepted connection.
#[derive(Clone)]
pub(crate) enum Protocol {
  Http1,
  #[cfg(feature = "http2")]
  H2c,
  #[cfg(feature = "tls")]
  Tls(Arc<rustls::ServerConfig>),
}

/// [`Protocol`] as one worker holds it.
pub(crate) enum WorkerProtocol {
  Http1,
  #[cfg(feature = "http2")]
  H2c,
  #[cfg(feature = "tls")]
  Tls(TlsAcceptor),
}

impl Protocol {
  // Each worker gets its own config copy so handshakes do not share one reference count.
  pub(crate) fn for_worker(&self) -> WorkerProtocol {
    match self {
      Self::Http1 => WorkerProtocol::Http1,
      #[cfg(feature = "http2")]
      Self::H2c => WorkerProtocol::H2c,
      #[cfg(feature = "tls")]
      Self::Tls(config) => WorkerProtocol::Tls(TlsAcceptor::from(Arc::new((**config).clone()))),
    }
  }
}
