use std::fs::File;
use std::future::Future;
use std::io;
use std::io::Read;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use bytes::Bytes;
use futures_util::Stream;
use tokio::task::JoinHandle;

/// An HTTP/1.1 response whose client stalls holds up to five of these, so below 512 KiB.
const BLOCK: u64 = 96 << 10;

/// Reads each piece where it stays until it is sent, and the next one in the meantime.
pub(super) struct ReadAhead {
  state: State,
  left: u64,
}

enum State {
  Idle(File),
  Reading(JoinHandle<io::Result<(File, Bytes)>>),
  Done,
}

impl ReadAhead {
  /// Streams `length` bytes from where `file` stands; nothing is read before the first poll.
  pub(super) fn new(file: File, length: u64) -> Self {
    Self {
      state: State::Idle(file),
      left: length,
    }
  }

  fn read(&mut self, file: File) -> State {
    let len = self.left.min(BLOCK);
    if len == 0 {
      return State::Done;
    }
    self.left -= len;
    State::Reading(tokio::task::spawn_blocking(move || {
      let mut piece = Vec::with_capacity(len as usize);
      (&file).take(len).read_to_end(&mut piece)?;
      if piece.len() as u64 != len {
        return Err(io::Error::new(
          io::ErrorKind::UnexpectedEof,
          "file truncated during transfer",
        ));
      }
      Ok((file, Bytes::from(piece)))
    }))
  }
}

impl Stream for ReadAhead {
  type Item = io::Result<Bytes>;

  fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    loop {
      let read = match &mut self.state {
        State::Idle(_) => {
          if let State::Idle(file) = std::mem::replace(&mut self.state, State::Done) {
            self.state = self.read(file);
          }
          continue;
        }
        State::Reading(read) => ready!(Pin::new(read).poll(cx)),
        State::Done => return Poll::Ready(None),
      };
      self.state = State::Done;
      let piece = read
        .unwrap_or_else(|_| Err(io::Error::other("file read failed")))
        .map(|(file, piece)| {
          self.state = self.read(file);
          piece
        });
      return Poll::Ready(Some(piece));
    }
  }
}
