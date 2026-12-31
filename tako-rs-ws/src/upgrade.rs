use std::borrow::Cow;
use std::future::Future;
use std::marker::PhantomData;
use std::time::Duration;

use futures_util::future::Either;
use http::StatusCode;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::body::Terms;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Local;
use tako_rs_core::router::Locality;
use tako_rs_core::router::Shared;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;
use tako_rs_core::upgrade::OnUpgrade;
use tako_rs_core::upgrade::Upgraded;
use tako_rs_io::conn::UpgradeRegistry;
use tako_rs_io::conn::UpgradeSession;
use tako_rs_io::conn::Watch;

use super::WebSocket;
use super::driver::Driver;
use super::handshake;
use super::runtime;
use super::socket::Config;
use super::socket::Core;

#[cfg(test)]
mod tests;

/// Opens the WebSocket a request asks for, over any HTTP version, and runs `handler` on it. An
/// option that cannot work, such as a `keep_alive` of zero, answers `500`.
pub struct WebSocketUpgrade<H, Fut, L = Shared> {
  request: Request,
  handler: H,
  protocols: Vec<Cow<'static, str>>,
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

  /// Subprotocols the server speaks, in order of preference; [`WebSocket::protocol`] tells
  /// which one the client took.
  pub fn protocols<I, S>(mut self, list: I) -> Self
  where
    I: IntoIterator<Item = S>,
    S: Into<Cow<'static, str>>,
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
    let accept = match handshake::open(&self.request) {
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
    let protocol =
      handshake::negotiate_subprotocol(self.request.headers(), &self.protocols).cloned();
    let response = handshake::switching(accept, protocol.as_deref());
    let Self {
      mut request,
      handler,
      config,
      upgrade_timeout,
      max_lifetime,
      ..
    } = self;
    let session = match Handover::take(&mut request) {
      Ok(handover) => handover.map(|handover| Session {
        handover,
        handler,
        protocol,
        config,
        upgrade_timeout,
        max_lifetime,
        _locality: PhantomData,
      }),
      Err(status) => return (handshake::rejection(status), None),
    };

    (response, session)
  }
}

/// What a session takes over from the request that opens it.
pub struct Handover {
  on_upgrade: OnUpgrade,
  terms: Terms,
  /// The entry in the server's list of sessions, which a stopping server closes.
  lease: Option<UpgradeSession>,
}

impl Handover {
  /// `None` for a connection that cannot be upgraded; the status is the one of a server that
  /// stops.
  pub fn take(request: &mut Request) -> Result<Option<Self>, StatusCode> {
    let Some(on_upgrade) = tako_rs_core::upgrade::on(request) else {
      return Ok(None);
    };
    let extensions = request.extensions();
    let lease = (extensions.get::<UpgradeRegistry>())
      .map(|registry| registry.register().ok_or(StatusCode::SERVICE_UNAVAILABLE))
      .transpose()?;
    Ok(Some(Self {
      on_upgrade,
      terms: Terms::of(extensions),
      lease,
    }))
  }
}

pub(super) struct Session<H, L> {
  handover: Handover,
  handler: H,
  protocol: Option<Cow<'static, str>>,
  config: Config,
  upgrade_timeout: Option<Duration>,
  max_lifetime: Option<Duration>,
  _locality: PhantomData<fn() -> L>,
}

impl<H, L: Locality> Session<H, L> {
  pub(super) async fn run<Fut>(mut self)
  where
    H: FnOnce(WebSocket<L>) -> Fut,
    Fut: Future<Output = ()>,
  {
    let lease = self.handover.lease.take();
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
      let upgrade = std::pin::pin!(Self::upgrade(
        self.handover.on_upgrade,
        self.upgrade_timeout
      ));
      match &mut stopping {
        Some(stopping) => match futures_util::future::select(upgrade, stopping).await {
          Either::Left((upgraded, _)) => upgraded,
          Either::Right(_) => None,
        },
        None => upgrade.await,
      }
    };
    let Some(upgraded) = upgraded else { return };

    let core = L::cell(Core::new(upgraded, self.config).under(self.handover.terms));
    let socket = WebSocket::new(core.clone()).speaking(self.protocol);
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
#[doc(hidden)]
pub fn spawn_session<H, Fut>(handover: Handover, handler: H)
where
  H: FnOnce(WebSocket) -> Fut + Send + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  let session = Session::<H, Shared> {
    handover,
    handler,
    protocol: None,
    config: Config::default(),
    upgrade_timeout: None,
    max_lifetime: None,
    _locality: PhantomData,
  };
  tako_rs_io::rt::spawn(session.run());
}

impl<H, Fut> Responder for WebSocketUpgrade<H, Fut>
where
  H: FnOnce(WebSocket) -> Fut + Send + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  fn into_response(self) -> Response {
    let (response, session) = self.accept();
    if let Some(session) = session {
      tako_rs_io::rt::spawn(session.run());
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
      && tako_rs_io::rt::spawn_local(session.run()).is_err()
    {
      tracing::error!("WebSocketUpgrade::new_local needs a thread-per-core worker");
      return handshake::rejection(StatusCode::INTERNAL_SERVER_ERROR);
    }
    response
  }
}
