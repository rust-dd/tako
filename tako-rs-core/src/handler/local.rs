//! Registration bounds once a router may be local: only a shared router needs a handler's
//! future to be `Send`.

use super::Handler;
use super::HandlerFuture;
use super::Loan;
use super::RouteHandler;
use super::private::Token;
use crate::router::Local;
use crate::router::Mode;
use crate::router::Shared;
use crate::types::Request;

impl<H, T: 'static> RouteHandler<T, Shared> for H
where
  H: Handler<T, call(..): Send>,
{
  fn answer<L: Loan<Closure = Self>>(loan: L, req: Request) -> HandlerFuture {
    // SAFETY: the bound proves `call`'s future `Send`, and `start` erases that future.
    unsafe { H::start(loan, req, Token(())).assume() }
  }
}

impl<H: Handler<T>, T: 'static> RouteHandler<T, Local> for H {
  fn answer<L: Loan<Closure = Self>>(
    loan: L,
    req: Request,
  ) -> HandlerFuture<<Local as Mode>::Kind> {
    // SAFETY: a local router's kind is never `Send`, so it claims nothing about the future.
    unsafe { H::start(loan, req, Token(())).assume() }
  }
}
