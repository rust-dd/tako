//! Where `WebTransport::on_session` leaves its callback for the HTTP/3 driver, which finds it
//! once the router answered the CONNECT request.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use super::WebTransportSession;

#[cfg(not(feature = "compio"))]
pub(crate) type SessionFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
#[cfg(feature = "compio")]
pub(crate) type SessionFuture = Pin<Box<dyn Future<Output = ()>>>;

pub(crate) type SessionHandler = Box<dyn FnOnce(WebTransportSession) -> SessionFuture + Send>;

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
