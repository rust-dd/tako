use std::future::Future;
use std::marker::PhantomData;
use std::time::Duration;

use futures_util::future::Either;
use http::HeaderValue;
use http::StatusCode;
use http::header;

use super::WebSocket;
use super::driver::Driver;
use super::handshake;
use super::runtime;
use super::socket::Config;
use super::socket::Core;
use crate::body::TakoBody;
use crate::extractors::body::Terms;
use crate::responder::Responder;
use crate::router::Local;
use crate::router::Locality;
use crate::router::Shared;
use crate::server_support::UpgradeRegistry;
use crate::server_support::UpgradeSession;
use crate::server_support::Watch;
use crate::types::Request;
use crate::types::Response;
use crate::upgrade::OnUpgrade;
use crate::upgrade::Upgraded;

#[cfg(test)]
mod tests;

/// Answers an HTTP/1.1 upgrade request and runs `handler` on the WebSocket connection, on any
/// thread for a [`Shared`] session or on the accepting worker for a [`Local`] one.
/// Invalid buffer sizes, limits that exceed addressable allocation sizes and a `keep_alive` of
/// zero return HTTP 500.
pub struct WebSocketUpgrade<H, Fut, L = Shared> {
  request: Request,
  handler: H,
  protocols: Vec<&'static str>,
  allowed_origins: Option<Vec<String>>,
  config: Config,
  upgrade_timeout: Option<Duration>,
  max_lifetime: Option<Duration>,
  _future: PhantomData<fn() -> (Fut, L)>,
}

impl<H, Fut> WebSocketUpgrade<H, Fut>
where
  H: FnOnce(WebSocket) -> Fut + Send + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  pub fn new(request: Request, handler: H) -> Self {
    Self::with(request, handler)
  }
}

impl<H, Fut> WebSocketUpgrade<H, Fut, Local>
where
  H: FnOnce(WebSocket<Local>) -> Fut + 'static,
  Fut: Future<Output = ()> + 'static,
{
  /// An upgrade whose handler need not be `Send`: it runs on the thread-per-core worker that
  /// accepted the connection, and a multi-threaded server answers 500.
  ///
  /// ```rust
  /// use std::rc::Rc;
  /// use tako::responder::Responder;
  /// use tako::router::Router;
  /// use tako::types::Request;
  /// use tako::ws::{Message, WebSocketUpgrade};
  ///
  /// async fn chat(request: Request) -> impl Responder {
  ///     WebSocketUpgrade::new_local(request, |mut socket| async move {
  ///         let greeting = Rc::new("hi");
  ///         while let Some(Ok(_)) = socket.recv().await {
  ///             let _ = socket.send(Message::text(*greeting)).await;
  ///         }
  ///     })
  /// }
  ///
  /// let mut router = Router::new();
  /// router.get("/chat", chat);
  /// ```
  pub fn new_local(request: Request, handler: H) -> Self {
    Self::with(request, handler)
  }
}

impl<H, Fut, L> WebSocketUpgrade<H, Fut, L> {
  fn with(request: Request, handler: H) -> Self {
    Self {
      request,
      handler,
      protocols: Vec::new(),
      allowed_origins: None,
      config: Config::default(),
      upgrade_timeout: None,
      max_lifetime: None,
      _future: PhantomData,
    }
  }

  /// Subprotocols the server speaks, in order of preference.
  pub fn protocols<I, S>(mut self, list: I) -> Self
  where
    I: IntoIterator<Item = S>,
    S: Into<&'static str>,
  {
    self.protocols = list.into_iter().map(Into::into).collect();
    self
  }

  /// Accepts only these `Origin` values; without the list every origin passes.
  pub fn allowed_origins<I, S>(mut self, origins: I) -> Self
  where
    I: IntoIterator<Item = S>,
    S: Into<String>,
  {
    self.allowed_origins = Some(origins.into_iter().map(Into::into).collect());
    self
  }

  /// Largest frame payload accepted, 1 MiB by default.
  pub fn max_frame_size(mut self, n: usize) -> Self {
    self.config.limits.max_frame_size = n;
    self
  }

  /// Largest message accepted, 1 MiB by default.
  pub fn max_message_size(mut self, n: usize) -> Self {
    self.config.limits.max_message_size = n;
    self
  }

  /// Least room for one read, 4 KiB by default; the buffer grows to fit larger frames.
  /// Must be between 1 byte and 64 KiB.
  pub fn read_buffer_size(mut self, n: usize) -> Self {
    self.config.read_buffer_size = n;
    self
  }

  /// Queued bytes past which `send` writes at once, 64 KiB by default.
  pub fn write_buffer_size(mut self, n: usize) -> Self {
    self.config.write_buffer_size = n;
    self
  }

  /// How long to wait for the server to hand over the upgraded connection.
  pub fn upgrade_timeout(mut self, d: Duration) -> Self {
    self.upgrade_timeout = Some(d);
    self
  }

  /// Pings a peer that has been silent for `period`, and closes the connection with 1001 when it
  /// stays silent for another one. The handler is dropped then, as by [`max_lifetime`].
  ///
  /// [`max_lifetime`]: Self::max_lifetime
  pub fn keep_alive(mut self, period: Duration) -> Self {
    self.config.keep_alive = Some(period);
    self
  }

  /// Closes the connection with 1001 once it has been open this long.
  pub fn max_lifetime(mut self, d: Duration) -> Self {
    self.max_lifetime = Some(d);
    self
  }

  pub(super) fn accept(self) -> (Response, Option<Session<H, L>>) {
    if !self.config.is_valid() {
      tracing::error!(config = ?self.config, "invalid WebSocket configuration");
      return (
        handshake::rejection(StatusCode::INTERNAL_SERVER_ERROR),
        None,
      );
    }
    let accept = match handshake::accept(&self.request) {
      Ok(accept) => accept,
      Err(status) => return (handshake::rejection(status), None),
    };
    if !handshake::origin_allowed(self.request.headers(), self.allowed_origins.as_deref()) {
      let forbidden = http::Response::builder()
        .status(StatusCode::FORBIDDEN)
        .body(TakoBody::from("origin not allowed"))
        .expect("valid forbidden response");
      return (forbidden, None);
    }
    let mut response = http::Response::builder()
      .status(StatusCode::SWITCHING_PROTOCOLS)
      .header(header::UPGRADE, "websocket")
      .header(header::CONNECTION, "Upgrade")
      .header(header::SEC_WEBSOCKET_ACCEPT, accept);
    if let Some(protocol) =
      handshake::negotiate_subprotocol(self.request.headers(), &self.protocols)
    {
      response = response.header(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static(protocol),
      );
    }
    let response = response
      .body(TakoBody::empty())
      .expect("valid upgrade response");
    let Self {
      mut request,
      handler,
      config,
      upgrade_timeout,
      max_lifetime,
      ..
    } = self;
    let terms = Terms::of(request.extensions());
    let session = crate::upgrade::on(&mut request)
      .map(|on_upgrade| {
        let lease = match request.extensions().get::<UpgradeRegistry>() {
          Some(registry) => Some(registry.register().ok_or(())?),
          None => None,
        };

        Ok::<_, ()>(Session {
          on_upgrade,
          handler,
          config,
          terms,
          upgrade_timeout,
          max_lifetime,
          lease,
          _locality: PhantomData,
        })
      })
      .transpose();
    let Ok(session) = session else {
      return (handshake::rejection(StatusCode::SERVICE_UNAVAILABLE), None);
    };

    (response, session)
  }
}

pub(super) struct Session<H, L> {
  on_upgrade: OnUpgrade,
  handler: H,
  config: Config,
  terms: Terms,
  upgrade_timeout: Option<Duration>,
  max_lifetime: Option<Duration>,
  lease: Option<UpgradeSession>,
  _locality: PhantomData<fn() -> L>,
}

impl<H, L: Locality> Session<H, L> {
  pub(super) async fn run<Fut>(mut self)
  where
    H: FnOnce(WebSocket<L>) -> Fut,
    Fut: Future<Output = ()>,
  {
    let lease = self.lease.take();
    let stopping = lease.as_ref().map(UpgradeSession::stopping);
    let run = self.run_socket(stopping);

    match lease {
      Some(lease) => lease.run(run).await,
      None => run.await,
    }
  }

  async fn run_socket<Fut>(self, mut stopping: Option<Watch>)
  where
    H: FnOnce(WebSocket<L>) -> Fut,
    Fut: Future<Output = ()>,
  {
    let upgraded = {
      let upgrade = std::pin::pin!(Self::upgrade(self.on_upgrade, self.upgrade_timeout));
      match &mut stopping {
        Some(stopping) => match futures_util::future::select(upgrade, stopping).await {
          Either::Left((upgraded, _)) => upgraded,
          Either::Right(_) => None,
        },
        None => upgrade.await,
      }
    };
    let Some(upgraded) = upgraded else { return };

    let core = L::cell(Core::new(upgraded, self.config).under(self.terms));
    let socket = WebSocket::new(core.clone());
    let handler = async move { (self.handler)(socket).await };
    Driver::<L, _>::new(core, handler, self.max_lifetime)
      .with_shutdown(stopping)
      .await;
  }

  async fn upgrade(mut on_upgrade: OnUpgrade, timeout: Option<Duration>) -> Option<Upgraded> {
    let upgraded = match timeout {
      Some(limit) => {
        match futures_util::future::select(&mut on_upgrade, runtime::sleep(limit)).await {
          Either::Left((Ok(upgraded), _)) => upgraded,
          _ => return None,
        }
      }
      None => match on_upgrade.await {
        Ok(upgraded) => upgraded,
        Err(_) => return None,
      },
    };

    Some(upgraded)
  }
}

/// Runs `handler` on the connection once the server hands it over, with default settings.
#[cfg(feature = "async-graphql")]
pub(crate) fn spawn_session<H, Fut>(
  on_upgrade: OnUpgrade,
  lease: Option<UpgradeSession>,
  terms: Terms,
  handler: H,
) where
  H: FnOnce(WebSocket) -> Fut + Send + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  let session = Session::<H, Shared> {
    on_upgrade,
    handler,
    config: Config::default(),
    terms,
    upgrade_timeout: None,
    max_lifetime: None,
    lease,
    _locality: PhantomData,
  };
  crate::rt::spawn(session.run());
}

impl<H, Fut> Responder for WebSocketUpgrade<H, Fut>
where
  H: FnOnce(WebSocket) -> Fut + Send + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  fn into_response(self) -> Response {
    let (response, session) = self.accept();
    if let Some(session) = session {
      crate::rt::spawn(session.run());
    }
    response
  }
}

impl<H, Fut> Responder for WebSocketUpgrade<H, Fut, Local>
where
  H: FnOnce(WebSocket<Local>) -> Fut + 'static,
  Fut: Future<Output = ()> + 'static,
{
  fn into_response(self) -> Response {
    let (response, session) = self.accept();
    if let Some(session) = session
      && crate::rt::spawn_local(session.run()).is_err()
    {
      tracing::error!("WebSocketUpgrade::new_local needs a thread-per-core worker");
      return handshake::rejection(StatusCode::INTERNAL_SERVER_ERROR);
    }
    response
  }
}
