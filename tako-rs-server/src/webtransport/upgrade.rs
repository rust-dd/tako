//! Where `WebTransport::on_session` leaves its callback for the HTTP/3 driver, which finds it
//! once the router answered the CONNECT request.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use super::WebTransportSession;
use crate::quic::LocalTask;
use crate::quic::SendTask;

/// A session's handler: from `on_session` it runs on any server, from `on_session_local` only on
/// a thread-per-core worker.
pub(crate) enum SessionHandler {
  Shared(Box<dyn FnOnce(WebTransportSession) -> SendTask + Send>),
  Local(Box<dyn FnOnce(WebTransportSession) -> LocalTask + Send>),
}

#[derive(Clone, Default)]
pub(crate) struct SessionSlot(Arc<Mutex<Option<SessionHandler>>>);

impl SessionSlot {
  pub(super) fn fill(&self, handler: SessionHandler) {
    *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(handler);
  }

  pub(crate) fn take(&self) -> Option<SessionHandler> {
    self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
  }
}
