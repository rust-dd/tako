//! Model Context Protocol servers on `rmcp`, the official SDK: [`Mcp`] is a handler, so
//! middleware, limits and timeouts apply to it as to any other route.
//!
//! ```rust
//! use rmcp::handler::server::wrapper::Parameters;
//! use rmcp::schemars;
//! use tako::mcp::Mcp;
//! use tako::router::Router;
//!
//! #[derive(serde::Deserialize, schemars::JsonSchema)]
//! struct Sum {
//!   a: i64,
//!   b: i64,
//! }
//!
//! #[derive(Clone)]
//! struct Calculator;
//!
//! #[rmcp::tool_router(server_handler)]
//! impl Calculator {
//!   #[rmcp::tool(description = "Adds two numbers")]
//!   async fn add(&self, Parameters(Sum { a, b }): Parameters<Sum>) -> String {
//!     (a + b).to_string()
//!   }
//! }
//!
//! let mut router = Router::new();
//! router.post("/mcp", Mcp::new(Calculator));
//! ```

mod extract;
mod response;
mod within;

use std::future::Future;
use std::io;
use std::sync::Arc;

pub use extract::Extract;
use http::Method;
use http_body_util::Full;
use rmcp::ServerHandler;
use rmcp::transport::streamable_http_server::SessionManager;
use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;
use rmcp::transport::streamable_http_server::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use tokio::runtime::Handle;

use self::within::Within;
use crate::extractors::body::collect_body;
use crate::handler::Handler;
use crate::responder::Responder;
use crate::router::MaybeSend;
use crate::server_support::DrainSignal;
use crate::types::Request;
use crate::types::Response;

type Factory<S> = Arc<dyn Fn() -> io::Result<S> + Send + Sync>;

/// The handler of an MCP endpoint, for a `POST` route. Tools run on the server's Tokio runtime,
/// or under Compio on one that all endpoints of the process share.
pub struct Mcp<S, M = NeverSessionManager> {
  service: StreamableHttpService<S, M>,
  factory: Factory<S>,
  sessions: Arc<M>,
  runtime: Option<Handle>,
  drain: Option<DrainSignal>,
}

impl<S, M> Clone for Mcp<S, M> {
  fn clone(&self) -> Self {
    Self {
      service: self.service.clone(),
      factory: Arc::clone(&self.factory),
      sessions: Arc::clone(&self.sessions),
      runtime: self.runtime.clone(),
      drain: self.drain.clone(),
    }
  }
}

impl<S: ServerHandler + Send + 'static> Mcp<S> {
  /// Answers each request with a clone of `server`.
  #[must_use]
  pub fn new(server: S) -> Self
  where
    S: Clone + Sync,
  {
    Self::from_fn(move || Ok(server.clone()))
  }

  /// Answers each request, or each session, with a server from `factory`.
  #[must_use]
  pub fn from_fn(factory: impl Fn() -> io::Result<S> + Send + Sync + 'static) -> Self {
    // The body limit is the router's, which has read the body by then.
    let config = StreamableHttpServerConfig::default()
      .with_legacy_session_mode(false)
      .with_json_response(true)
      .with_max_request_body_bytes(usize::MAX)
      .enforce_origin_validation();
    let sessions = Arc::<NeverSessionManager>::default();
    Self::build(Arc::new(factory), sessions, config, None, None)
  }

  /// Keeps a session in memory for each client older than revision 2026-07-28, which has to reach
  /// this process every time. The path needs `GET` and `DELETE` routes too.
  #[must_use]
  pub fn sessions(self) -> Mcp<S, LocalSessionManager> {
    self.session_manager(LocalSessionManager::default())
  }
}

impl<S: ServerHandler + Send + 'static, M: SessionManager> Mcp<S, M> {
  fn build(
    factory: Factory<S>,
    sessions: Arc<M>,
    config: StreamableHttpServerConfig,
    runtime: Option<Handle>,
    drain: Option<DrainSignal>,
  ) -> Self {
    let make = Arc::clone(&factory);
    Self {
      service: StreamableHttpService::new(move || make(), Arc::clone(&sessions), config),
      factory,
      sessions,
      runtime,
      drain,
    }
  }

  /// [`sessions`](Mcp::sessions) kept by `manager`.
  #[must_use]
  pub fn session_manager<N: SessionManager>(self, manager: N) -> Mcp<S, N> {
    let config = self.service.config.with_legacy_session_mode(true);
    Mcp::build(
      self.factory,
      Arc::new(manager),
      config,
      self.runtime,
      self.drain,
    )
  }

  /// The hosts, each with or without a port, that clients may reach the endpoint by; any other
  /// `Host` gets a 403. The default is loopback only.
  #[must_use]
  pub fn hosts(self, hosts: impl IntoIterator<Item = impl Into<String>>) -> Self {
    self.config(|config| config.with_allowed_hosts(hosts))
  }

  /// The web origins, such as `https://app.example.com`, whose pages may call the endpoint. By
  /// default a request with an `Origin` header gets a 403.
  #[must_use]
  pub fn origins(self, origins: impl IntoIterator<Item = impl Into<String>>) -> Self {
    self.config(|config| config.with_allowed_origins(origins))
  }

  /// Changes any other setting of the transport.
  #[must_use]
  pub fn config(
    self,
    change: impl FnOnce(StreamableHttpServerConfig) -> StreamableHttpServerConfig,
  ) -> Self {
    let config = change(self.service.config);
    Self::build(
      self.factory,
      self.sessions,
      config,
      self.runtime,
      self.drain,
    )
  }

  /// Runs the tools on `runtime`, a Tokio runtime with I/O and time enabled.
  #[must_use]
  pub fn runtime(mut self, runtime: Handle) -> Self {
    self.runtime = Some(runtime);
    self
  }

  /// Ends the streams that a client keeps open for notifications once `signal` begins; tools
  /// that still run finish.
  #[must_use]
  pub fn drain_signal(mut self, signal: DrainSignal) -> Self {
    self.drain = Some(signal);
    self
  }
}

/// Marks the [`Handler`] of an [`Mcp`].
#[doc(hidden)]
pub enum Endpoint {}

impl<S, M> Handler<Endpoint> for Mcp<S, M>
where
  S: ServerHandler + Send + 'static,
  M: SessionManager,
{
  fn call(&self, mut req: Request) -> impl Future<Output = Response> + MaybeSend {
    async move {
      let body = match collect_body(&mut req).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
      };
      let drain = self.drain.as_ref().filter(|_| listens(&req));
      let request = req.map(|_| Full::new(body));
      let runtime = self.runtime.clone().or_else(within::shared_runtime);
      let answer = Box::pin(self.service.handle(request));
      let response = match &runtime {
        Some(runtime) => Within::new(answer, runtime.clone()).await,
        None => answer.await,
      };
      response::convert(response, runtime, drain)
    }
  }
}

/// Whether the answer to `req` stays open for notifications.
fn listens(req: &Request) -> bool {
  let method = req.headers().get("mcp-method");
  req.method() == Method::GET || method.is_some_and(|name| name == "subscriptions/listen")
}
