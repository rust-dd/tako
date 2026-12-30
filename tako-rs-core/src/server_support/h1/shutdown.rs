//! What a shutdown does to a connection.

use std::future::Future;
use std::pin::Pin;

use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use super::Driver;
use crate::server_support::Stage;
use crate::types::Request;
use crate::types::Response;

/// Whether the client has sent a request on the connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Client {
  New,
  Known,
}

impl<S, M, F> Driver<S, M, F>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  pub(super) fn graceful_shutdown(self: Pin<&mut Self>, stage: Stage) {
    let this = self.get_mut();
    this.keep_alive = false;
    if let Some(exchange) = &mut this.exchange {
      exchange.meta.keep_alive = false;
      this.closing = true;
    }
    this.closing |= match stage {
      Stage::Serving | Stage::LastRequest => false,
      // Part of the next request may be here already.
      Stage::FirstRequest => this.client == Client::Known && this.read.is_empty(),
      Stage::Closing => true,
    };
  }
}
