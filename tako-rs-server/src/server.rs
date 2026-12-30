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

use tako_rs_core::router::Router;
use tako_rs_core::server_support::UpgradeRegistry;

use crate::ServerConfig;
use crate::serve::mode::ServeMode;

mod affinity;
pub(crate) mod backend;
mod balance;
mod bind;
mod drain;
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
pub use drain::DrainSignal;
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
#[cfg(feature = "proxy-protocol")]
pub use listen::Proxy;
#[cfg(feature = "http3")]
pub use listen::Quic;
#[cfg(unix)]
pub use listen::RawUnix;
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
use self::listen::Spec;
use self::run::Context;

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
    fn listeners(&mut self) -> &mut Vec<(super::Spec<Self::Runtime>, super::listen::Address)>;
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

  /// Begins `signal` when the server stops accepting, which is after
  /// [`ServerConfig::shutdown_delay`]. A signal may belong to several servers, and begins with
  /// the first.
  pub fn drain_signal(mut self, signal: DrainSignal) -> Self {
    self.common.notices.drains.push(signal);
    self
  }

  /// Writes a qlog file per HTTP/3 connection into an existing directory.
  #[cfg(feature = "http3-qlog")]
  pub fn h3_qlog_dir(mut self, directory: impl Into<PathBuf>) -> Self {
    self.common.qlog_dir = Some(directory.into());
    self
  }
}

impl<M: Mode> ServerBuilder<M> {
  /// Adds a listener that speaks `protocol` on `address`. Every listener shares the router and
  /// the shutdown.
  pub fn listen<P: Listen<M>>(mut self, protocol: P, address: impl IntoAddress) -> Self {
    let entry = (
      listen::sealed::IntoSpec::into_spec(protocol),
      address.into_address(),
    );
    mode::Sealed::listeners(&mut self.mode).push(entry);
    self
  }
}

/// Validates the configuration, sets up the router, and binds every listener for `workers`,
/// an HTTP/3 or QUIC listener for `quic_drivers`.
fn prepare<B: Runtime, M: ServeMode>(
  common: Common,
  listeners: Vec<(Spec<B>, listen::Address)>,
  workers: usize,
  quic_drivers: usize,
  backlog: i32,
  router: Router<M>,
) -> Result<Prepared<B, M>, ServerError> {
  common.config.validate()?;
  if backlog <= 0 {
    let error = std::io::Error::new(std::io::ErrorKind::InvalidInput, "backlog must be positive");
    return Err(error.into());
  }
  #[cfg(feature = "tako-tracing")]
  tako_rs_core::tracing::init_tracing();
  #[cfg(feature = "plugins")]
  router.setup_plugins_once()?;
  router.check_state()?;
  let bound = bind::bind(
    listeners,
    workers,
    quic_drivers,
    backlog,
    &common.config,
    #[cfg(feature = "http3-qlog")]
    common.qlog_dir.as_deref(),
  )?;
  let ctx = Context {
    router: Arc::new(router),
    config: Arc::new(common.config),
    upgrades: UpgradeRegistry::default(),
    alt_svc: alt_svc(&bound),
  };
  tracing::debug!(config = ?ctx.config, "server configuration");
  #[cfg(feature = "http3-qlog")]
  let qlog = common.qlog_dir.is_some();
  #[cfg(not(feature = "http3-qlog"))]
  let qlog = false;
  listener::check_settings(&bound, &ctx.config, qlog);
  listener::check_file_limit(&bound, ctx.config.max_connections);
  let listeners = (bound.iter())
    .map(|bound| Listener::new(&bound.serve, bound.sockets.first()))
    .collect();
  Ok(Prepared {
    ctx,
    bound,
    listeners,
    notices: common.notices,
  })
}

/// The `Alt-Svc` value that points clients at the first HTTP/3 listener, if there is one.
fn alt_svc<B: Runtime>(bound: &[Bound<B>]) -> Option<http::HeaderValue> {
  #[cfg(feature = "http3")]
  for listener in bound {
    if let (bind::Serve::H3(_), Some(bind::Socket::Quic(socket, _))) =
      (&listener.serve, listener.sockets.first())
    {
      let port = socket.local_addr().ok()?.port();
      return http::HeaderValue::try_from(format!("h3=\":{port}\"; ma=86400")).ok();
    }
  }
  let _ = bound;
  None
}

/// A server ready to start: its shared context and bound listeners, and what they are.
struct Prepared<B: Runtime, M: tako_rs_core::router::Mode> {
  ctx: Context<M>,
  bound: Vec<Bound<B>>,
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
