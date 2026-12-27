//! Files the socket takes straight from the page cache.

use std::fs::File;
use std::future::Future;
use std::task::Context;
use std::task::Poll;

use tako_rs_proto::h1::BodyEncoder;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use super::Driver;
use super::Phase;
use crate::body::TakoBody;
use crate::types::Request;
use crate::types::Response;

/// Sends up to so many bytes of a file, from where it stands, to the connection without reading
/// them. It returns how many went out, or `None` when they have to be read.
pub type SendFile<S> = fn(&S, &mut Context<'_>, &File, u64, usize) -> Poll<Option<usize>>;

/// The most one call takes, so that a client that keeps up shares the worker.
const PIECE: usize = 1 << 20;
/// Below this, one write with the head costs less than the calls a file takes.
const SMALLEST: u64 = 64 << 10;

/// Whether all that `encoder` still owes is a file the connection can send itself.
pub(super) fn is_sendable(body: &mut TakoBody, encoder: BodyEncoder) -> bool {
  let BodyEncoder::Length(length) = encoder else {
    return false;
  };
  length >= SMALLEST && (body.as_file()).is_some_and(|file| file.sendable() == Some(length))
}

impl<S, M, F> Driver<S, M, F>
where
  S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
  M: FnMut(Request) -> F + Unpin,
  F: Future<Output = Response>,
{
  /// Sends the next piece of a file once all before it is written.
  pub(super) fn poll_file(&mut self, cx: &mut Context<'_>) -> bool {
    let (Some(send), Some(io), Some(exchange)) =
      (self.calls.send_file, &self.io, &mut self.exchange)
    else {
      return false;
    };
    let Phase::File(body, encoder) = &mut exchange.phase else {
      return false;
    };
    if !self.output.is_idle() {
      return false;
    }
    let sent = body.as_file().map_or(Poll::Ready(None), |file| {
      file.poll_send(PIECE, |file, start, len| send(io, cx, file, start, len))
    });
    match (sent, encoder) {
      (Poll::Pending, _) => return false,
      (Poll::Ready(Some(sent)), BodyEncoder::Length(left)) => {
        *left -= sent as u64;
        if *left == 0 {
          exchange.phase = Phase::Sent;
        }
      }
      (Poll::Ready(_), encoder) => {
        exchange.phase = Phase::Body(std::mem::take(body), *encoder);
      }
    }
    true
  }
}
