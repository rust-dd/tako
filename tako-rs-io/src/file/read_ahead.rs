use std::fs::File;
use std::future::Future;
use std::io;
use std::io::Read;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use bytes::Bytes;
use futures_util::Stream;
use tokio::task::JoinHandle;

use super::page_cache;

/// An HTTP/1.1 response whose client stalls holds up to five of these, so below 512 KiB.
const BLOCK: u64 = 96 << 10;

/// Hands out pieces the page cache holds as they are asked for. Others are read on a blocking
/// thread, each one while the one before it is sent.
pub(super) struct ReadAhead {
  state: State,
  /// Where the last byte to send ends in the file.
  end: u64,
  left: u64,
  /// Whether the file system can read from the page cache alone.
  cache: bool,
}

enum State {
  Idle(File),
  Reading(JoinHandle<io::Result<Piece>>),
  Done,
}

struct Piece {
  file: File,
  data: Vec<u8>,
  cached: bool,
}

impl ReadAhead {
  /// Streams `length` bytes from `start`, where `file` stands; nothing is read before the first
  /// poll.
  pub(super) fn new(file: File, start: u64, length: u64) -> Self {
    Self {
      state: State::Idle(file),
      end: start + length,
      left: length,
      cache: true,
    }
  }

  /// The bytes not handed out, unless some of them are being read.
  pub(super) fn unread(&self) -> Option<u64> {
    matches!(self.state, State::Idle(_)).then_some(self.left)
  }

  /// Has `send` take up to `max` bytes past this reader: it gets the file, where that stands and
  /// how much to send. `None` when they have to be read.
  pub(super) fn poll_send(
    &mut self,
    max: usize,
    send: impl FnOnce(&File, u64, usize) -> Poll<Option<usize>>,
  ) -> Poll<Option<usize>> {
    let State::Idle(file) = &self.state else {
      return Poll::Ready(None);
    };
    let len = self.left.min(max as u64) as usize;
    let sent = send(file, self.end - self.left, len);
    if let Poll::Ready(Some(sent)) = sent {
      self.left -= sent as u64;
    }
    sent
  }

  fn next_len(&mut self) -> Option<usize> {
    let len = self.left.min(BLOCK);
    self.left -= len;
    (len > 0).then_some(len as usize)
  }
}

impl Stream for ReadAhead {
  type Item = io::Result<Bytes>;

  fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    let this = &mut *self;
    loop {
      match std::mem::replace(&mut this.state, State::Done) {
        State::Idle(file) => {
          let Some(len) = this.next_len() else {
            return Poll::Ready(None);
          };
          let cached = this.cache.then(|| page_cache::read(&file, len)).flatten();
          this.cache = cached.is_some();
          let data = cached.unwrap_or_default();
          if data.len() == len {
            this.state = State::Idle(file);
            return Poll::Ready(Some(Ok(Bytes::from(data))));
          }
          this.state = State::Reading(tokio::task::spawn_blocking(move || {
            Piece::complete(file, data, len)
          }));
        }
        State::Reading(mut read) => {
          let Poll::Ready(piece) = Pin::new(&mut read).poll(cx) else {
            this.state = State::Reading(read);
            return Poll::Pending;
          };
          let piece = piece.unwrap_or_else(|_| Err(io::Error::other("file read failed")))?;
          if piece.cached {
            this.state = State::Idle(piece.file);
          } else if let Some(len) = this.next_len() {
            let cache = this.cache;
            this.state = State::Reading(tokio::task::spawn_blocking(move || {
              Piece::read(piece.file, len, cache)
            }));
          }
          return Poll::Ready(Some(Ok(Bytes::from(piece.data))));
        }
        State::Done => return Poll::Ready(None),
      }
    }
  }
}

impl Piece {
  fn read(file: File, len: usize, cache: bool) -> io::Result<Self> {
    let data = cache.then(|| page_cache::read(&file, len)).flatten();
    match data {
      Some(data) if data.len() == len => Ok(Self {
        file,
        data,
        cached: true,
      }),
      data => Self::complete(file, data.unwrap_or_default(), len),
    }
  }

  /// Reads the rest of a piece of `len` bytes, waiting for the disk.
  fn complete(file: File, mut data: Vec<u8>, len: usize) -> io::Result<Self> {
    let rest = len - data.len();
    data.reserve_exact(rest);
    (&file).take(rest as u64).read_to_end(&mut data)?;
    if data.len() != len {
      return Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "file truncated during transfer",
      ));
    }
    Ok(Self {
      file,
      data,
      cached: false,
    })
  }
}
