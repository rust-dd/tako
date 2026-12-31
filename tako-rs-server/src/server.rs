//! One server builder for every runtime, worker model and protocol.
//!
//! ```no_run
//! # fn main() -> Result<(), tako_rs_server::ServerError> {
//! use tako_rs_core::router::Router;
//! use tako_rs_server::{Backend, Http1, Server};
//!
//! let mut router = Router::new();
//! router.get("/", || async { "hello" });
//! Server::builder()
//!   .thread_per_core(Backend::Tokio)
//!   .listen(Http1, "0.0.0.0:8080")
//!   .serve(router)
//! # }
//! ```

#[cfg(feature = "http3-qlog")]
use std::path::PathBuf;
use std::sync::Arc;

use tako_rs_core::router::AnyRouter;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::DrainSignal;
use tako_rs_core::server_support::UpgradeRegistry;

use crate::ServerConfig;

mod affinity;
pub(crate) mod backend;
mod balance;
mod bind;
mod error;
mod handle;
pub(crate) mod handler;
mod listen;
mod listener;
mod multi;
mod per_core;
mod run;
mod socket;
pub(crate) mod supervisor;

pub use backend::Backend;
#[cfg(feature = "compio")]
pub use backend::Compio;
pub use backend::Runtime;
pub use backend::Tokio;
pub use backend::WorkStealing;
pub use error::WorkerError;
pub use error::WorkerErrorKind;
pub use handle::ServerError;
pub use handle::ServerHandle;
pub use listen::Address;
#[cfg(feature = "http2")]
pub use listen::H2c;
#[cfg(feature = "http3")]
pub use listen::H3;
pub use listen::Http;
pub use listen::Http1;
pub use listen::IntoAddress;
pub use listen::Listen;
pub use listen::ListenHttp;
#[cfg(feature = "proxy-protocol")]
pub use listen::Proxy;
#[cfg(feature = "http3")]
pub use listen::Quic;
#[cfg(unix)]
pub use listen::RawUnix;
pub use listen::RunsOn;
pub use listen::Tcp;
#[cfg(feature = "tls")]
pub use listen::Tls;
#[cfg(feature = "udp")]
pub use listen::Udp;
#[cfg(unix)]
pub use listen::Unix;
#[cfg(all(target_os = "linux", feature = "vsock"))]
pub use listen::Vsock;
pub use listener::Listener;
pub use multi::CurrentRuntime;
pub use multi::MultiThreaded;
pub use per_core::ThreadPerCore;
pub use supervisor::WorkerState;
#[cfg(unix)]
pub use tako_rs_core::conn_info::UnixPeerAddr;

use self::bind::Bound;
use self::listen::Entry;
use self::run::AnyContext;

/// Builds servers: `Server::builder()`, then a worker model, then listeners.
#[derive(Debug, Clone, Copy)]
pub struct Server;

impl Server {
  pub fn builder() -> ServerBuilder<Unset> {
    ServerBuilder {
      mode: Unset,
      common: Common::default(),
    }
  }
}

/// A server being built; `M` is its worker model.
#[must_use = "a server runs once `start` or `serve` is called"]
pub struct ServerBuilder<M> {
  mode: M,
  common: Common,
}

#[derive(Default)]
struct Common {
  config: ServerConfig,
  notices: supervisor::Notices,
  #[cfg(feature = "http3-qlog")]
  qlog_dir: Option<PathBuf>,
}

/// No worker model picked yet.
#[derive(Debug, Clone, Copy)]
pub struct Unset;

/// A worker model that holds listeners.
pub trait Mode: mode::Sealed {}

mod mode {
  pub trait Sealed {
    #[doc(hidden)]
    type Runtime: super::Runtime;
    /// Whether its raw handlers' futures stay on the worker that started them.
    #[doc(hidden)]
    type Locality: tako_rs_core::router::Locality;
    #[doc(hidden)]
    fn listeners(&mut self) -> &mut Vec<super::Entry<Self::Runtime>>;
  }
}

impl ServerBuilder<Unset> {
  /// One single-threaded runtime per core, each with its own `SO_REUSEPORT` socket for every
  /// listener; a connection stays on the core that starts serving it.
  pub fn thread_per_core<B: Runtime>(self, backend: B) -> ServerBuilder<ThreadPerCore<B>> {
    ServerBuilder {
      mode: ThreadPerCore::new(backend),
      common: self.common,
    }
  }

  /// One work-stealing runtime whose threads share every listener; it runs on its own threads
  /// unless [`ServerBuilder::on_current_runtime`] picks the caller's.
  pub fn multi_threaded<B: WorkStealing>(self, backend: B) -> ServerBuilder<MultiThreaded<B>> {
    ServerBuilder {
      mode: MultiThreaded::new(backend),
      common: self.common,
    }
  }
}

impl<M> ServerBuilder<M> {
  /// Connection limits, timeouts and protocol settings for every listener. Limits such as
  /// `max_connections` hold per listener and, thread-per-core, per worker.
  pub fn config(mut self, config: ServerConfig) -> Self {
    self.common.config = config;
    self
  }

  /// Runs `hook` once when shutdown begins, before the server stops accepting: after a signal,
  /// [`ServerHandle::trigger`] or a worker failure. It must not block.
  pub fn on_shutdown(mut self, hook: impl FnOnce() + Send + 'static) -> Self {
    self.common.notices.hooks.push(Box::new(hook));
    self
  }

  /// Begins `signal` when the server stops accepting, after [`ServerConfig::shutdown_delay`]. A
  /// signal of several servers begins with the first.
  pub fn drain_signal(mut self, signal: DrainSignal) -> Self {
    self.common.notices.drains.push(signal);
    self
  }

  /// Writes a qlog file for each HTTP/3 and raw QUIC connection into an existing directory.
  #[cfg(feature = "http3-qlog")]
  pub fn h3_qlog_dir(mut self, directory: impl Into<PathBuf>) -> Self {
    self.common.qlog_dir = Some(directory.into());
    self
  }
}

impl<M: Mode> ServerBuilder<M> {
  /// Adds a listener that speaks `protocol` on `address` and serves the router of `start` or
  /// `serve`. All listeners share the configuration and the shutdown.
  pub fn listen<P: Listen<M>>(self, protocol: P, address: impl IntoAddress) -> Self {
    self.entry(protocol, address, None)
  }

  /// [`Self::listen`] for a listener with a router of its own, such as an internal port. Several
  /// listeners can serve clones of one `Arc<Router>`.
  pub fn listen_with<P, R>(
    self,
    protocol: P,
    address: impl IntoAddress,
    router: impl Into<Arc<Router<R>>>,
  ) -> Self
  where
    P: ListenHttp<M>,
    R: RunsOn<M>,
  {
    self.entry(protocol, address, Some(R::into_any(router.into())))
  }

  fn entry<P: Listen<M>>(
    mut self,
    protocol: P,
    address: impl IntoAddress,
    router: Option<AnyRouter>,
  ) -> Self {
    mode::Sealed::listeners(&mut self.mode).push(Entry {
      spec: listen::sealed::IntoSpec::into_spec(protocol),
      address: address.into_address(),
      router,
    });
    self
  }
}

/// Validates the configuration, sets up the routers, and binds every listener for `workers`,
/// an HTTP/3 or QUIC listener for `quic_drivers`.
fn prepare<B: Runtime>(
  common: Common,
  listeners: Vec<Entry<B>>,
  workers: usize,
  quic_drivers: usize,
  backlog: i32,
  router: AnyRouter,
) -> Result<Prepared<B>, ServerError> {
  common.config.validate()?;
  if backlog <= 0 {
    let error = std::io::Error::new(std::io::ErrorKind::InvalidInput, "backlog must be positive");
    return Err(error.into());
  }
  #[cfg(feature = "tako-tracing")]
  tako_rs_core::tracing::init_tracing();
  let own = (listeners.iter()).filter_map(|listener| listener.router.as_ref());
  for router in std::iter::once(&router).chain(own) {
    match router {
      AnyRouter::Shared(router) => set_up(router)?,
      #[cfg(local_router)]
      AnyRouter::Local(router) => set_up(router)?,
    }
  }
  let bound = bind::bind(
    listeners,
    &router,
    workers,
    quic_drivers,
    backlog,
    &common.config,
    #[cfg(feature = "http3-qlog")]
    common.qlog_dir.as_deref(),
  )?;
  let config = Arc::new(common.config);
  tracing::debug!(?config, "server configuration");
  #[cfg(feature = "http3-qlog")]
  let qlog = common.qlog_dir.is_some();
  #[cfg(not(feature = "http3-qlog"))]
  let qlog = false;
  listener::check_settings(&bound, &config, qlog);
  listener::check_file_limit(&bound, config.max_connections);
  let listeners = (bound.iter())
    .map(|bound| Listener::new(&bound.serve, bound.sockets.first()))
    .collect();
  let upgrades = UpgradeRegistry::default();
  let contexts = (bound.iter())
    .map(|listener| {
      let (config, upgrades) = (Arc::clone(&config), upgrades.clone());
      let alt_svc = alt_svc(&bound, &listener.router);
      AnyContext::new(listener.router.clone(), config, upgrades, alt_svc)
    })
    .collect::<Vec<_>>();
  Ok(Prepared {
    config,
    upgrades,
    bound: bound.into_iter().zip(contexts).collect(),
    listeners,
    notices: common.notices,
  })
}

/// Runs the plugins of a router and checks that its handlers have their state.
fn set_up<M: tako_rs_core::router::Mode>(router: &Router<M>) -> Result<(), ServerError> {
  #[cfg(feature = "plugins")]
  router.setup_plugins_once()?;
  router.check_state()?;
  Ok(())
}

/// The `Alt-Svc` value that points the clients of `router` at its first HTTP/3 listener.
fn alt_svc<B: Runtime>(bound: &[Bound<B>], router: &AnyRouter) -> Option<http::HeaderValue> {
  #[cfg(feature = "http3")]
  for listener in (bound.iter()).filter(|listener| listener.router.is(router)) {
    if let (bind::Serve::H3(_), Some(bind::Socket::Quic(socket, _))) =
      (&listener.serve, listener.sockets.first())
    {
      let port = socket.local_addr().ok()?.port();
      return http::HeaderValue::try_from(format!("h3=\":{port}\"; ma=86400")).ok();
    }
  }
  let _ = (bound, router);
  None
}

/// A server ready to start: its bound listeners with what they serve, and what they are.
struct Prepared<B: Runtime> {
  config: Arc<ServerConfig>,
  upgrades: UpgradeRegistry,
  bound: Vec<(Bound<B>, AnyContext)>,
  listeners: Vec<Listener>,
  notices: supervisor::Notices,
}

/// Blocks until Ctrl+C, SIGTERM or the server's end, then drains it and returns its result.
fn serve_until_signal(handle: ServerHandle) -> Result<(), ServerError> {
  let signalled = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(ServerError::from)
    .and_then(|runtime| runtime.block_on(handle.signalled()));
  handle.trigger();
  let result = handle.wait();
  signalled.and(result)
}

/// Default listen backlog for every TCP listener.
const BACKLOG: i32 = 1024;
