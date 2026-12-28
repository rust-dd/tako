//! What every listener of a server shares, and a bound listener cloned for each worker.

use std::sync::Arc;

use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::UpgradeSupervisor;
use tako_rs_core::types::BoxError;

use super::backend::Runtime;
use super::bind::Serve;
use crate::ServerConfig;

/// What every listener of one server shares.
pub(crate) struct Context<M: Mode> {
  pub(crate) router: Arc<Router<M>>,
  pub(crate) config: Arc<ServerConfig>,
  pub(crate) upgrades: UpgradeRegistry,
  /// `h3=":port"` of the server's first HTTP/3 listener, sent by its TLS listeners.
  pub(crate) alt_svc: Option<http::HeaderValue>,
}

impl<M: Mode> Clone for Context<M> {
  fn clone(&self) -> Self {
    Self {
      router: Arc::clone(&self.router),
      config: Arc::clone(&self.config),
      upgrades: self.upgrades.clone(),
      alt_svc: self.alt_svc.clone(),
    }
  }
}

impl<M: Mode> Context<M> {
  pub(super) fn service(&self, protocol: crate::serve::Protocol) -> crate::serve::Service<M> {
    crate::serve::Service {
      router: Arc::clone(&self.router),
      protocol,
      alt_svc: self.alt_svc.clone(),
      upgrades: UpgradeSupervisor::new(self.upgrades.clone()),
    }
  }
}

impl<B: Runtime> Clone for Serve<B> {
  fn clone(&self) -> Self {
    match self {
      Self::Http(protocol) => Self::Http(protocol.clone()),
      #[cfg(feature = "http3")]
      Self::H3(tls) => Self::H3(Arc::clone(tls)),
      Self::Tcp(handler) => Self::Tcp(handler.clone()),
      #[cfg(feature = "udp")]
      Self::Udp(handler) => Self::Udp(handler.clone()),
      #[cfg(unix)]
      Self::RawUnix(handler) => Self::RawUnix(handler.clone()),
      #[cfg(feature = "http3")]
      Self::Quic(connections, handler) => Self::Quic(Arc::clone(connections), handler.clone()),
    }
  }
}

pub(super) fn mismatch() -> BoxError {
  "listener and socket kinds do not match".into()
}
