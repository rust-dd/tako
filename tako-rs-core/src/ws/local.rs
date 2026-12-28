//! WebSocket sessions whose handler may be `!Send`, run on a local router's worker.

use std::convert::Infallible;
use std::future::Future;
use std::future::Ready;
use std::marker::PhantomData;
use std::time::Duration;

use http::StatusCode;

use super::WebSocket;
use super::WebSocketUpgrade;
use super::handshake;
use crate::extractors::FromRequest;
use crate::types::Request;
use crate::types::Response;

type Pending = WebSocketUpgrade<fn(WebSocket) -> Ready<()>, Ready<()>>;

/// An upgrade whose session handler may be `!Send`; awaiting `on_upgrade` makes the handler
/// `!Send`, so only a local router accepts it. Off a local router's worker it answers 500.
///
/// ```rust
/// use std::rc::Rc;
/// use tako::router::Router;
/// use tako::types::Response;
/// use tako::ws::{LocalWebSocketUpgrade, Message};
///
/// async fn chat(upgrade: LocalWebSocketUpgrade) -> Response {
///     upgrade
///         .on_upgrade(|mut socket| async move {
///             let greeting = Rc::new("hi");
///             while let Some(Ok(_)) = socket.recv().await {
///                 let _ = socket.send(Message::text(*greeting)).await;
///             }
///         })
///         .await
/// }
///
/// let mut router = Router::local();
/// router.get("/chat", chat);
/// ```
pub struct LocalWebSocketUpgrade {
  upgrade: Pending,
  _local: PhantomData<*const ()>,
}

fn unset(_: WebSocket) -> Ready<()> {
  std::future::ready(())
}

impl LocalWebSocketUpgrade {
  /// Answers the upgrade; once the server hands the connection over, `handler` runs on this
  /// worker.
  #[allow(
    clippy::unused_async_trait_impl,
    reason = "awaiting the `!Send` upgrade is what keeps shared routers from accepting it"
  )]
  pub async fn on_upgrade<H, Fut>(self, handler: H) -> Response
  where
    H: FnOnce(WebSocket) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
  {
    if !crate::rt::on_local_worker() {
      tracing::error!("LocalWebSocketUpgrade needs a thread-per-core worker of a local router");
      return handshake::rejection(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let (response, session) = self.upgrade.with_handler(handler).accept();
    if let Some(session) = session {
      crate::rt::spawn_local(session.run());
    }
    response
  }

  /// Subprotocols the server speaks, in order of preference.
  pub fn protocols<I, S>(self, list: I) -> Self
  where
    I: IntoIterator<Item = S>,
    S: Into<&'static str>,
  {
    self.map(|upgrade| upgrade.protocols(list))
  }

  /// Accepts only these `Origin` values; without the list every origin passes.
  pub fn allowed_origins<I, S>(self, origins: I) -> Self
  where
    I: IntoIterator<Item = S>,
    S: Into<String>,
  {
    self.map(|upgrade| upgrade.allowed_origins(origins))
  }

  /// Largest frame payload accepted, 16 MiB by default.
  pub fn max_frame_size(self, n: usize) -> Self {
    self.map(|upgrade| upgrade.max_frame_size(n))
  }

  /// Largest message accepted, 64 MiB by default.
  pub fn max_message_size(self, n: usize) -> Self {
    self.map(|upgrade| upgrade.max_message_size(n))
  }

  /// Initial read buffer capacity, 4 KiB by default; between 1 byte and 64 KiB.
  pub fn read_buffer_size(self, n: usize) -> Self {
    self.map(|upgrade| upgrade.read_buffer_size(n))
  }

  /// Queued bytes past which `send` writes at once, 64 KiB by default.
  pub fn write_buffer_size(self, n: usize) -> Self {
    self.map(|upgrade| upgrade.write_buffer_size(n))
  }

  /// How long to wait for the server to hand over the upgraded connection.
  pub fn upgrade_timeout(self, d: Duration) -> Self {
    self.map(|upgrade| upgrade.upgrade_timeout(d))
  }

  /// Closes the connection with 1001 once it has been open this long.
  pub fn max_lifetime(self, d: Duration) -> Self {
    self.map(|upgrade| upgrade.max_lifetime(d))
  }

  fn map(self, f: impl FnOnce(Pending) -> Pending) -> Self {
    Self {
      upgrade: f(self.upgrade),
      _local: PhantomData,
    }
  }
}

impl<'a> FromRequest<'a> for LocalWebSocketUpgrade {
  type Error = Infallible;
  const READY: crate::extractors::Ready = crate::extractors::Ready::Always;

  fn from_request(
    req: &'a mut Request,
  ) -> impl Future<Output = Result<Self, Self::Error>> + Send + 'a {
    let request = std::mem::take(req);
    async move {
      Ok(Self {
        upgrade: WebSocketUpgrade::new(request, unset as fn(WebSocket) -> Ready<()>),
        _local: PhantomData,
      })
    }
  }
}
