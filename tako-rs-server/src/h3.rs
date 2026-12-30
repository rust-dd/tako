//! HTTP/3 on tako's engine, as an application of the QUIC driver: request handlers are polled
//! inline, with no task per request.

mod conn;
mod control;
mod handlers;
mod request;
mod response;
#[cfg(feature = "webtransport")]
mod wt;

use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use quinn_proto::StreamId;
use quinn_proto::VarInt;
use tako_rs_core::router::Mode;
use tako_rs_core::router::Router;
use tako_rs_core::server_support::Answer;
use tako_rs_core::server_support::UpgradeRegistry;
use tako_rs_core::types::Response;
use tako_rs_proto::h3::Code;
use tako_rs_proto::h3::conn::Config;

use crate::ServerConfig;
use crate::quic::Io;
use crate::quic::Quic;

/// The HTTP/3 side of one driver: the router, and what its connections share.
pub(crate) struct Http3<M: Mode> {
  router: Arc<Router<M>>,
  handlers: handlers::Handlers<Answer<M>>,
  scratch: conn::Scratch,
  engine: Config,
  /// How long requests may finish after GOAWAY, and a WebTransport session after its end.
  goaway_grace: Duration,
  /// Half of `ServerConfig::send_timeout`.
  half_send: Option<Duration>,
  /// Where a WebSocket registers; `None` offers clients none.
  websockets: Option<UpgradeRegistry>,
}

impl<M: Mode> Http3<M> {
  pub(crate) fn new(
    router: Arc<Router<M>>,
    config: &ServerConfig,
    upgrades: &UpgradeRegistry,
  ) -> Self {
    let websockets = config.websockets(upgrades.worker_handle());
    // Browsers require extended CONNECT, datagrams and the session limit before a session.
    #[cfg(feature = "webtransport")]
    let engine = Config {
      enable_connect_protocol: true,
      enable_datagram: true,
      webtransport_sessions: Some(1),
      ..Config::default()
    };
    #[cfg(not(feature = "webtransport"))]
    let engine = Config {
      enable_connect_protocol: websockets.is_some(),
      ..Config::default()
    };
    Self {
      router,
      handlers: handlers::Handlers::new(),
      scratch: conn::Scratch::default(),
      engine,
      goaway_grace: config.h3_goaway_grace.min(config.drain_timeout),
      half_send: config
        .send_timeout
        .filter(|timeout| !timeout.is_zero())
        .map(|timeout| timeout / 2),
      websockets,
    }
  }
}

impl<M: Mode> crate::quic::App for Http3<M> {
  type Conn = conn::Conn<M>;
  type Done = (StreamId, Response);

  const NAME: &'static str = "HTTP/3";

  fn grace(&self) -> Duration {
    self.goaway_grace
  }

  fn connect(&mut self, quic: Quic, _: &mut Io<'_, '_>) -> conn::Conn<M> {
    conn::Conn::new(quic, self)
  }

  fn begin(&mut self) {
    self.scratch.date.expire();
  }

  fn stop(&mut self) {
    if let Some(websockets) = &self.websockets {
      websockets.trigger();
    }
  }

  fn poll_done(&mut self, cx: &mut Context<'_>) -> Poll<Option<(usize, Self::Done)>> {
    loop {
      match std::task::ready!(self.handlers.poll_next(cx)) {
        Some((key, id, Ok(response))) => return Poll::Ready(Some((key, (id, response)))),
        // Aborted with its connection.
        Some((_, _, Err(_))) => {}
        None => return Poll::Ready(None),
      }
    }
  }
}

fn varint(code: Code) -> VarInt {
  VarInt::from_u64(code.0).unwrap_or(VarInt::from_u32(0x102))
}
