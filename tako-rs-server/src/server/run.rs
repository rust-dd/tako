//! What a listener serves with, cloned for each worker.

use std::sync::Arc;

use tako_rs_core::router::AnyRouter;
#[cfg(local_router)]
use tako_rs_core::router::Local;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::router::Shared;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::server_support::UpgradeSupervisor;
use tako_rs_core::types::BoxError;

use super::backend::Runtime;
use super::bind::Serve;
use crate::ServerConfig;

/// What one listener serves with; the configuration and the upgrades are the server's.
pub(crate) struct Context<M: Mode> {
  pub(crate) router: Arc<Router<M>>,
  pub(crate) config: Arc<ServerConfig>,
  pub(crate) upgrades: UpgradeRegistry,
  /// `h3=":port"` of the first HTTP/3 listener with this router, sent by a TLS listener.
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

/// The context of a listener whose router has either mode.
#[derive(Clone)]
pub(crate) enum AnyContext {
  Shared(Context<Shared>),
  #[cfg(local_router)]
  Local(Context<Local>),
}

impl AnyContext {
  pub(super) fn new(
    router: AnyRouter,
    config: Arc<ServerConfig>,
    upgrades: UpgradeRegistry,
    alt_svc: Option<http::HeaderValue>,
  ) -> Self {
    match router {
      AnyRouter::Shared(router) => Self::Shared(Context {
        router,
        config,
        upgrades,
        alt_svc,
      }),
      #[cfg(local_router)]
      AnyRouter::Local(router) => Self::Local(Context {
        router,
        config,
        upgrades,
        alt_svc,
      }),
    }
  }

  /// The context on a multi-threaded server, where [`super::RunsOn`] keeps local routers out.
  pub(super) fn shared(self) -> Context<Shared> {
    match self {
      Self::Shared(ctx) => ctx,
      #[cfg(local_router)]
      Self::Local(_) => unreachable!("a local router on a multi-threaded server"),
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
