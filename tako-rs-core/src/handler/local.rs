//! Registration bounds once a router may be local: only a shared router needs a handler's
//! future to be `Send`.

use super::BoxHandler;
use super::Handler;
use super::HandlerFuture;
use super::RouteHandler;
use super::SendHandler;
use super::private::Token;
use crate::router::Local;
use crate::router::Shared;
use crate::types::Request;

impl<H, T> RouteHandler<T, Shared> for H
where
  H: Handler<T, call(..): Send> + Clone,
{
  #[allow(
    clippy::redundant_closure_for_method_calls,
    reason = "the method's type names `T`, which would then have to be 'static"
  )]
  fn into_box_handler(self) -> BoxHandler<Shared> {
    BoxHandler::erasing(H::ENTRIES, self, |handler, req| handler.call_send(req))
  }
}

impl<H: Handler<T> + Clone, T> RouteHandler<T, Local> for H {
  fn into_box_handler(self) -> BoxHandler<Local> {
    BoxHandler::erasing(H::ENTRIES, self, |handler, req| {
      // SAFETY: a local router's kind is never `Send`, so it claims nothing about the future.
      unsafe { handler.call_erased(req, Token(())).assume() }
    })
  }
}

impl<H, T> SendHandler<T> for H
where
  H: Handler<T, call(..): Send> + Clone,
{
  fn call_send(self, req: Request) -> HandlerFuture {
    // SAFETY: the bound proves `call`'s future `Send`, and `call_erased` erases that future.
    unsafe { self.call_erased(req, Token(())).assume() }
  }
}
