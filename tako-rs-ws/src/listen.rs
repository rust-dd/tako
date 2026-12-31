//! Reads while the handler does not: pings get their answer, and the end of the peer is noticed.

use std::task::Context;
use std::task::Poll;

use super::Error;
use super::Message;
use super::protocol::Front;
use super::protocol::State;
use super::socket::Core;

/// Reads in one poll, after which other tasks get their turn.
const READS: usize = 4;

/// Who waits for the next message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Reader {
  #[default]
  Nobody,
  /// The handler's own task, which asks again whenever it runs.
  Handler,
  /// Another task, until its next message.
  Other,
}

impl Core {
  /// The handler's task runs again and has yet to ask for a message.
  pub(super) fn begin_poll(&mut self) {
    self.owner.enter();
    if self.reader == Reader::Handler {
      self.reader = Reader::Nobody;
    }
  }

  /// Takes the control frames in front of the next message unless somebody waits for one.
  pub(super) fn listen(&mut self, cx: &mut Context<'_>) {
    if self.reader != Reader::Nobody || self.read_done || self.finished {
      return;
    }
    for _ in 0..READS {
      match self.protocol.control(&mut self.read_buf) {
        Ok(Front::Data) => return,
        Ok(Front::Nothing) => {}
        Ok(Front::Close(close)) => return self.hang_up(Some(Ok(close))),
        Err(error) => {
          self.protocol.fail(error);
          return self.hang_up(Some(Err(error.into())));
        }
      }
      match self.poll_read_more(cx) {
        Poll::Pending => return,
        Poll::Ready(Ok(0)) => {
          let reset = self.protocol.eof().err();
          return self.hang_up(reset.map(|error| Err(error.into())));
        }
        Poll::Ready(Ok(_)) => {}
        Poll::Ready(Err(error)) => return self.hang_up(Some(Err(Error::Io(error)))),
      }
    }
    cx.waker().wake_by_ref();
  }

  /// Keeps what ended the connection for `recv`, and wakes whoever waits to send.
  fn hang_up(&mut self, last: Option<Result<Message, Error>>) {
    let _ = self.end(None);
    self.last = last;
    self.wake_waiting();
  }

  /// Both sides are done, but the handler still has the socket.
  pub(super) fn is_over(&self) -> bool {
    self.read_done
      && self.is_connected()
      && matches!(self.protocol.state(), State::CloseReceived | State::Closed)
  }
}
