use std::future::Future;
#[cfg(any(unix, feature = "http3-qlog"))]
use std::path::PathBuf;
use std::pin::Pin;
#[cfg(feature = "udp")]
use std::sync::Arc;

use tako_rs_core::router::Router;
use tokio::net::TcpListener;

use super::handle::ServerError;
use super::handle::ServerHandle;
use super::spawn::make_handle;
use super::spawn::spawn_done;
#[cfg(feature = "tls")]
use super::spawn::tls_alpn_for_tcp;
use super::tls_cert::TlsCert;
#[cfg(feature = "tls")]
use super::tls_cert::build_rustls_server_config;
use crate::ServerConfig;

#[cfg(unix)]
mod raw_unix;

/// Fluent constructor for the tokio-runtime [`Server`].
#[derive(Debug, Default, Clone)]
pub struct ServerBuilder {
  config: ServerConfig,
  tls: Option<TlsCert>,
  #[cfg(feature = "http3-qlog")]
  h3_qlog_dir: Option<PathBuf>,
}

impl ServerBuilder {
  /// Builds the server after validating its configuration.
  pub fn try_build(self) -> Result<Server, crate::config::ServerConfigError> {
    self.config.validate()?;

    Ok(self.build())
  }

  /// Override the [`ServerConfig`] (drain timeout, h2 caps, `max_connections`, …).
  #[must_use]
  pub fn config(mut self, config: ServerConfig) -> Self {
    self.config = config;
    self
  }

  /// Attach TLS material for `spawn_tls` (`tls`) or `spawn_h3` (`http3`).
  #[must_use]
  pub fn tls(mut self, cert: TlsCert) -> Self {
    self.tls = Some(cert);
    self
  }

  /// Enables per-connection qlog files in an existing directory.
  #[cfg(feature = "http3-qlog")]
  #[must_use]
  pub fn h3_qlog_dir(mut self, directory: impl Into<PathBuf>) -> Self {
    self.h3_qlog_dir = Some(directory.into());
    self
  }

  /// Defers validation to startup; use [`Self::try_build`] to validate now.
  pub fn build(self) -> Server {
    Server {
      config: self.config,
      tls: self.tls,
      #[cfg(feature = "http3-qlog")]
      h3_qlog_dir: self.h3_qlog_dir,
    }
  }
}

/// Tokio-runtime server entry point. Construct with [`Server::builder`].
#[derive(Debug, Clone)]
pub struct Server {
  config: ServerConfig,
  // Kept without `tls`/`http3` so `ServerBuilder::tls` exists under every feature set.
  #[cfg_attr(not(any(feature = "tls", feature = "http3")), allow(dead_code))]
  tls: Option<TlsCert>,
  #[cfg(feature = "http3-qlog")]
  h3_qlog_dir: Option<PathBuf>,
}

impl Server {
  /// Start a fresh fluent builder.
  #[must_use]
  pub fn builder() -> ServerBuilder {
    ServerBuilder::default()
  }

  /// Borrow the underlying [`ServerConfig`].
  #[inline]
  pub fn config(&self) -> &ServerConfig {
    &self.config
  }

  /// Spawns HTTP/1; inspect [`ServerHandle::result`] for startup failures.
  pub fn spawn_http(&self, listener: TcpListener, router: Router) -> ServerHandle {
    self
      .try_spawn_http(listener, router)
      .unwrap_or_else(|error| super::spawn::failed_handle(error, self.config.drain_timeout))
  }

  /// Validates the router and listener before starting HTTP/1.
  pub fn try_spawn_http(
    &self,
    listener: TcpListener,
    router: Router,
  ) -> Result<ServerHandle, ServerError> {
    self.config.validate()?;

    #[cfg(feature = "plugins")]
    router.setup_plugins_once()?;
    let (handle, signal) = make_handle(self.config.drain_timeout, Some(listener.local_addr()?));
    spawn_done(
      &handle,
      crate::serve::on_tokio::run(
        listener,
        router,
        crate::serve::Protocol::Http1,
        signal,
        self.config.clone(),
        handle.upgrade_supervisor(),
      ),
    );
    Ok(handle)
  }

  /// Spawns HTTP/2 prior knowledge over TCP.
  #[cfg(feature = "http2")]
  pub fn spawn_h2c(&self, listener: TcpListener, router: Router) -> ServerHandle {
    self
      .try_spawn_h2c(listener, router)
      .unwrap_or_else(|error| super::spawn::failed_handle(error, self.config.drain_timeout))
  }

  /// Validates the router and listener before starting h2c.
  #[cfg(feature = "http2")]
  pub fn try_spawn_h2c(
    &self,
    listener: TcpListener,
    router: Router,
  ) -> Result<ServerHandle, ServerError> {
    self.config.validate()?;

    #[cfg(feature = "plugins")]
    router.setup_plugins_once()?;
    let (handle, signal) = make_handle(self.config.drain_timeout, Some(listener.local_addr()?));
    spawn_done(
      &handle,
      crate::serve::on_tokio::run(
        listener,
        router,
        crate::serve::Protocol::H2c,
        signal,
        self.config.clone(),
        handle.upgrade_supervisor(),
      ),
    );
    Ok(handle)
  }

  /// Spawns TLS HTTP; missing or invalid certificates are returned by `result()`.
  #[cfg(feature = "tls")]
  pub fn spawn_tls(&self, listener: TcpListener, router: Router) -> ServerHandle {
    self
      .try_spawn_tls(listener, router)
      .unwrap_or_else(|error| super::spawn::failed_handle(error, self.config.drain_timeout))
  }

  /// Validates certificates, plugin setup, and the listener before starting TLS.
  #[cfg(feature = "tls")]
  pub fn try_spawn_tls(
    &self,
    listener: TcpListener,
    router: Router,
  ) -> Result<ServerHandle, ServerError> {
    self.config.validate()?;

    let tls = self
      .tls
      .as_ref()
      .ok_or("TLS certificate configuration is required")?;
    let tls = build_rustls_server_config(tls, tls_alpn_for_tcp())?;
    #[cfg(feature = "plugins")]
    router.setup_plugins_once()?;
    let (handle, signal) = make_handle(self.config.drain_timeout, Some(listener.local_addr()?));
    spawn_done(
      &handle,
      crate::serve::on_tokio::run(
        listener,
        router,
        crate::serve::Protocol::Tls(tls),
        signal,
        self.config.clone(),
        handle.upgrade_supervisor(),
      ),
    );
    Ok(handle)
  }

  /// Spawns HTTP/3; startup failures are returned by `result()`.
  #[cfg(feature = "http3")]
  pub fn spawn_h3(&self, addr: impl Into<String>, router: Router) -> ServerHandle {
    self
      .try_spawn_h3(addr, router)
      .unwrap_or_else(|error| super::spawn::failed_handle(error, self.config.drain_timeout))
  }

  /// Validates TLS and binds the QUIC endpoint before starting HTTP/3.
  #[cfg(feature = "http3")]
  pub fn try_spawn_h3(
    &self,
    addr: impl Into<String>,
    router: Router,
  ) -> Result<ServerHandle, ServerError> {
    self.config.validate()?;

    let tls = self
      .tls
      .as_ref()
      .ok_or("TLS certificate configuration is required")?;
    let tls = build_rustls_server_config(tls, vec![b"h3".to_vec()])?;
    #[cfg(feature = "plugins")]
    router.setup_plugins_once()?;
    let endpoint = crate::server_h3::run::bind_endpoint(
      &addr.into(),
      tls,
      &self.config,
      #[cfg(feature = "http3-qlog")]
      self.h3_qlog_dir.as_deref(),
    )?;
    let (handle, signal) = make_handle(
      self.config.drain_timeout,
      Some(endpoint.endpoint.local_addr()?),
    );
    spawn_done(
      &handle,
      crate::server_h3::run::run_endpoint(
        endpoint,
        std::sync::Arc::new(router),
        Some(signal),
        self.config.clone(),
      ),
    );
    Ok(handle)
  }

  /// [`Self::try_spawn_h3`] on `workers` threads, each with its own `SO_REUSEPORT` socket, QUIC
  /// endpoint and current-thread runtime. A client whose address changes mid-connection may
  /// reach another worker, so QUIC connection migration is not supported.
  #[cfg(feature = "http3")]
  pub fn try_spawn_h3_per_thread(
    &self,
    addr: impl Into<String>,
    router: Router,
    workers: usize,
  ) -> Result<ServerHandle, ServerError> {
    self.config.validate()?;

    let tls = self
      .tls
      .as_ref()
      .ok_or("TLS certificate configuration is required")?;
    let tls = build_rustls_server_config(tls, vec![b"h3".to_vec()])?;
    #[cfg(feature = "plugins")]
    router.setup_plugins_once()?;
    let sockets = crate::server_h3::per_thread::bind_sockets(&addr.into(), workers)?;
    let (handle, signal) = make_handle(self.config.drain_timeout, Some(sockets[0].local_addr()?));
    spawn_done(
      &handle,
      crate::server_h3::per_thread::run(
        sockets,
        router,
        tls,
        signal,
        self.config.clone(),
        #[cfg(feature = "http3-qlog")]
        self.h3_qlog_dir.clone(),
      ),
    );
    Ok(handle)
  }

  /// Spawns HTTP over a Unix socket. Bind failures are returned by `result()`.
  #[cfg(unix)]
  pub fn spawn_unix_http(&self, path: impl Into<PathBuf>, router: Router) -> ServerHandle {
    if let Err(error) = self.config.validate() {
      return super::spawn::failed_handle(error.into(), self.config.drain_timeout);
    }

    let path = path.into();
    let config = self.config.clone();
    let (handle, signal) = make_handle(config.drain_timeout, None);
    let upgrades = handle.upgrade_supervisor();
    spawn_done(&handle, async move {
      let listener = crate::serve::on_tokio::UnixSocket::bind(path)?;
      let protocol = crate::serve::Protocol::Http1;
      crate::serve::on_tokio::run(listener, router, protocol, signal, config, upgrades).await
    });
    handle
  }

  /// Binds the Unix socket and validates plugins before starting HTTP.
  #[cfg(unix)]
  #[allow(clippy::unused_async_trait_impl, reason = "binding is synchronous now")]
  pub async fn try_spawn_unix_http(
    &self,
    path: impl Into<PathBuf>,
    router: Router,
  ) -> Result<ServerHandle, ServerError> {
    self.config.validate()?;

    let path = path.into();
    #[cfg(feature = "plugins")]
    router.setup_plugins_once()?;
    let listener = crate::serve::on_tokio::UnixSocket::bind(path)?;
    let config = self.config.clone();
    let (handle, signal) = make_handle(config.drain_timeout, None);
    let upgrades = handle.upgrade_supervisor();
    spawn_done(&handle, async move {
      let protocol = crate::serve::Protocol::Http1;
      crate::serve::on_tokio::run(listener, router, protocol, signal, config, upgrades).await
    });
    Ok(handle)
  }

  /// Spawns HTTP on a Linux vsock address.
  #[cfg(all(target_os = "linux", feature = "vsock"))]
  pub fn spawn_vsock_http(&self, cid: u32, port: u32, router: Router) -> ServerHandle {
    self
      .try_spawn_vsock_http(cid, port, router)
      .unwrap_or_else(|error| super::spawn::failed_handle(error, self.config.drain_timeout))
  }

  /// Binds the vsock listener before accepting HTTP connections.
  #[cfg(all(target_os = "linux", feature = "vsock"))]
  pub fn try_spawn_vsock_http(
    &self,
    cid: u32,
    port: u32,
    router: Router,
  ) -> Result<ServerHandle, ServerError> {
    self.config.validate()?;

    #[cfg(feature = "plugins")]
    router.setup_plugins_once()?;
    let listener = tokio_vsock::VsockListener::bind(tokio_vsock::VsockAddr::new(cid, port))?;
    let config = self.config.clone();
    let (handle, signal) = make_handle(config.drain_timeout, None);
    spawn_done(
      &handle,
      crate::serve::on_tokio::run(
        listener,
        router,
        crate::serve::Protocol::Http1,
        signal,
        config,
        handle.upgrade_supervisor(),
      ),
    );
    Ok(handle)
  }

  /// Spawns HTTP behind a PROXY-protocol listener.
  #[cfg(feature = "proxy-protocol")]
  pub fn spawn_proxy_protocol(&self, listener: TcpListener, router: Router) -> ServerHandle {
    self
      .try_spawn_proxy_protocol(listener, router)
      .unwrap_or_else(|error| super::spawn::failed_handle(error, self.config.drain_timeout))
  }

  /// Validates the router and listener before accepting PROXY connections.
  #[cfg(feature = "proxy-protocol")]
  pub fn try_spawn_proxy_protocol(
    &self,
    listener: TcpListener,
    router: Router,
  ) -> Result<ServerHandle, ServerError> {
    self.config.validate()?;

    #[cfg(feature = "plugins")]
    router.setup_plugins_once()?;
    let (handle, signal) = make_handle(self.config.drain_timeout, Some(listener.local_addr()?));
    spawn_done(
      &handle,
      crate::serve::on_tokio::run(
        listener,
        router,
        crate::serve::Protocol::ProxyHttp1,
        signal,
        self.config.clone(),
        handle.upgrade_supervisor(),
      ),
    );
    Ok(handle)
  }

  /// Spawn a raw TCP server. The handler receives each accepted stream.
  pub fn spawn_tcp_raw<F>(&self, addr: impl Into<String>, handler: F) -> ServerHandle
  where
    F: Fn(
        tokio::net::TcpStream,
        std::net::SocketAddr,
      ) -> Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>
      + Send
      + Sync
      + 'static,
  {
    self
      .try_spawn_tcp_raw(addr, handler)
      .unwrap_or_else(|error| super::spawn::failed_handle(error, self.config.drain_timeout))
  }

  /// Binds the socket before starting the raw transport.
  pub fn try_spawn_tcp_raw<F>(
    &self,
    addr: impl Into<String>,
    handler: F,
  ) -> Result<ServerHandle, ServerError>
  where
    F: Fn(
        tokio::net::TcpStream,
        std::net::SocketAddr,
      ) -> Pin<Box<dyn Future<Output = std::io::Result<()>> + Send>>
      + Send
      + Sync
      + 'static,
  {
    self.config.validate()?;

    let bound = std::net::TcpListener::bind(addr.into())?;
    bound.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(bound)?;
    let (handle, signal) = make_handle(self.config.drain_timeout, Some(listener.local_addr()?));
    let config = self.config.clone();
    spawn_done(&handle, async move {
      crate::server_tcp::run_listener(listener, handler, signal, config)
        .await
        .map_err(Into::into)
    });
    Ok(handle)
  }

  /// Spawn a raw UDP server. The handler receives each datagram.
  #[cfg(feature = "udp")]
  pub fn spawn_udp_raw<F>(&self, addr: impl Into<String>, handler: F) -> ServerHandle
  where
    F: Fn(
        Vec<u8>,
        std::net::SocketAddr,
        Arc<tokio::net::UdpSocket>,
      ) -> Pin<Box<dyn Future<Output = ()> + Send>>
      + Send
      + Sync
      + 'static,
  {
    self
      .try_spawn_udp_raw(addr, handler)
      .unwrap_or_else(|error| super::spawn::failed_handle(error, self.config.drain_timeout))
  }

  /// Binds the socket before starting the raw transport.
  #[cfg(feature = "udp")]
  pub fn try_spawn_udp_raw<F>(
    &self,
    addr: impl Into<String>,
    handler: F,
  ) -> Result<ServerHandle, ServerError>
  where
    F: Fn(
        Vec<u8>,
        std::net::SocketAddr,
        Arc<tokio::net::UdpSocket>,
      ) -> Pin<Box<dyn Future<Output = ()> + Send>>
      + Send
      + Sync
      + 'static,
  {
    self.config.validate()?;

    let bound = std::net::UdpSocket::bind(addr.into())?;
    bound.set_nonblocking(true)?;
    let socket = tokio::net::UdpSocket::from_std(bound)?;
    let (handle, signal) = make_handle(self.config.drain_timeout, Some(socket.local_addr()?));
    let config = self.config.clone();
    spawn_done(&handle, async move {
      crate::server_udp::run_socket(socket, handler, signal, config)
        .await
        .map_err(Into::into)
    });
    Ok(handle)
  }
}
