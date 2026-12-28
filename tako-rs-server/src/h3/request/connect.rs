//! A request stream's part in WebTransport: a CONNECT the router may accept, the session's
//! CONNECT stream after it did, or a stream the client opened for session data.

use bytes::Bytes;
use bytes::BytesMut;
use http::HeaderValue;
use http::Method;
use http::StatusCode;
use quinn_proto::StreamId;
use tako_rs_core::body::TakoBody;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Response;
use tako_rs_proto::fields::RequestHead;

use super::Exchange;
use crate::h3::conn::Core;
use crate::h3::conn::Ctx;
use crate::h3::wt::Handoff;
use crate::webtransport::SessionSlot;
use crate::webtransport::WebTransportClose;
use crate::webtransport::capsule;
use crate::webtransport::upgrade::SessionHandler;

/// What a request stream is to WebTransport.
#[derive(Default)]
pub(super) enum Wt {
  #[default]
  None,
  /// A CONNECT the router may accept as a session.
  Offer(SessionSlot),
  /// Accepted, for the connection to start.
  Accepted(SessionHandler),
  /// The session's CONNECT stream, with capsule bytes not parsed yet.
  Connect(BytesMut),
  /// A stream of session data, for the connection to take over.
  Handoff(Handoff),
}

impl Exchange {
  /// The connection has to act on what this stream became.
  pub(in crate::h3) fn has_news(&self) -> bool {
    matches!(self.wt, Wt::Accepted(_) | Wt::Handoff(_))
  }

  pub(super) fn is_handed_off(&self) -> bool {
    matches!(self.wt, Wt::Handoff(_))
  }

  pub(super) fn is_session(&self) -> bool {
    matches!(self.wt, Wt::Connect(_))
  }

  /// A slot for `on_session` when `head` is a WebTransport CONNECT this connection can take.
  pub(super) fn offer<M: Mode>(core: &mut Core<M>, head: &RequestHead) -> Option<SessionSlot> {
    let session = head.method == Method::CONNECT
      && head.protocol.as_deref() == Some(&b"webtransport"[..])
      && core.h3.config().webtransport_sessions.is_some();
    if !session || core.offered {
      return None;
    }
    let peer = core.h3.peer_settings();
    if peer.is_some_and(|peer| !peer.enable_webtransport || !peer.h3_datagram) {
      return None;
    }
    core.offered = true;
    Some(SessionSlot::default())
  }

  /// A 2xx answer to an offer whose handler called `on_session` accepts the session: its head
  /// gets the draft header Chrome needs, and the stream stays open. During a shutdown the answer is
  /// 503. A driver that is not `local` answers a session from `on_session_local` with 500.
  pub(super) fn accept<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    mut response: Response,
    local: bool,
  ) -> (Response, bool) {
    let Wt::Offer(slot) = std::mem::take(&mut self.wt) else {
      return (response, false);
    };
    let handler = slot.take();
    if response.status().is_success() {
      if !local && matches!(handler, Some(SessionHandler::Local(_))) {
        tracing::error!("WebTransport::on_session_local needs a thread-per-core worker");
        core.offered = false;
        return (StatusCode::INTERNAL_SERVER_ERROR.into_response(), false);
      }
      if handler.is_some() && core.h3.is_going_away() {
        core.offered = false;
        return (StatusCode::SERVICE_UNAVAILABLE.into_response(), false);
      }
      if let Some(handler) = handler {
        response.headers_mut().insert(
          "sec-webtransport-http3-draft",
          HeaderValue::from_static("draft02"),
        );
        *response.body_mut() = TakoBody::empty();
        self.upload = None;
        self.wt = Wt::Accepted(handler);
        return (response, true);
      }
      tracing::warn!("WebTransport route answered 2xx without calling WebTransport::on_session");
    }
    core.offered = false;
    (response, false)
  }

  /// The handler of an accepted session, which turns this stream into its CONNECT stream.
  pub(in crate::h3) fn take_accepted(&mut self) -> Option<SessionHandler> {
    match std::mem::take(&mut self.wt) {
      Wt::Accepted(handler) => {
        self.wt = Wt::Connect(BytesMut::new());
        Some(handler)
      }
      other => {
        self.wt = other;
        None
      }
    }
  }

  pub(in crate::h3) fn take_handoff(&mut self) -> Option<Handoff> {
    match std::mem::take(&mut self.wt) {
      Wt::Handoff(handoff) => Some(handoff),
      other => {
        self.wt = other;
        None
      }
    }
  }

  /// How the client ended the session on this CONNECT stream, if it did.
  pub(in crate::h3) fn session_close(&mut self) -> Option<WebTransportClose> {
    let close = match &mut self.wt {
      Wt::Connect(capsules) => capsule::find_close(capsules),
      _ => None,
    };
    close.or_else(|| (!self.reading).then(Default::default))
  }

  /// Finishes the CONNECT stream, after `capsule` if given.
  pub(in crate::h3) fn close_session<M: Mode>(
    &mut self,
    core: &mut Core<M>,
    id: StreamId,
    capsule: Option<Bytes>,
    ctx: &mut Ctx<'_, '_, M>,
  ) {
    if let Some(mut out) = self.out.take() {
      out.finish_with(capsule, &mut ctx.scratch.buf);
      self.drive(core, id, out, ctx);
    }
  }
}
