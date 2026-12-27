//! Sends straight from the caller's bytes: no operation owns or copies them.

use std::io;
use std::io::IoSlice;
use std::net::Shutdown;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use compio::driver::ToSharedFd;
use compio::io::AsyncWrite;
use compio::runtime::Runtime;
use compio::runtime::fd::PollFd;
use rustix::net::SendAncillaryBuffer;
use rustix::net::SendFlags;
use socket2::SockRef;
use socket2::Socket;

use super::queued;
use crate::serve::close_with_reset;

/// With `io_uring` the sockets are in blocking mode.
#[cfg(not(target_vendor = "apple"))]
const FLAGS: SendFlags = SendFlags::DONTWAIT.union(SendFlags::NOSIGNAL);
#[cfg(target_vendor = "apple")]
const FLAGS: SendFlags = SendFlags::DONTWAIT;
/// `sendmsg` fails with more than `IOV_MAX`.
const MAX_PARTS: usize = 1024;
/// With `io_uring` one system call submits the operations of many connections, which costs less up
/// to 4 KiB. The rest is margin: a change between the two ways waits for the driver.
const SMALL: usize = 8 << 10;
/// Sends before a wait on the driver, or a client that keeps up could hold the worker forever.
const TURN: u8 = 32;

pub(super) struct Writer<W> {
  /// Takes the sends of up to [`SMALL`] bytes with `io_uring`.
  small: Option<queued::Writer<W>>,
  socket: PollFd<Socket>,
  /// The next send first waits until the socket is writable.
  wait: bool,
  /// Sends since the last wait.
  turn: u8,
}

impl<W: AsyncWrite + ToSharedFd<Socket> + 'static> Writer<W> {
  pub(super) fn new(half: W) -> io::Result<Self> {
    let socket = PollFd::from_shared_fd(half.to_shared_fd())?;
    let polling = Runtime::with_current(|runtime| runtime.driver_type().is_polling());
    Ok(Self {
      small: (!polling).then(|| queued::Writer::new(half)),
      socket,
      wait: false,
      turn: 0,
    })
  }

  pub(super) fn poll_write(
    &mut self,
    cx: &mut Context<'_>,
    parts: &[IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    let parts = &parts[..parts.len().min(MAX_PARTS)];
    let offered = parts.iter().map(|part| part.len()).sum::<usize>();
    if let Some(small) = &mut self.small {
      if offered <= SMALL {
        return small.poll_write(cx, parts);
      }
      // What follows must not overtake it.
      ready!(small.poll_flush(cx))?;
    }
    loop {
      if self.wait {
        ready!(self.socket.poll_write_ready(cx))?;
        self.wait = false;
        self.turn = 0;
      }
      match self.send(parts) {
        Ok(sent) => {
          self.turn += 1;
          self.wait = sent < offered || self.turn == TURN;
          return Poll::Ready(Ok(sent));
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => self.wait = true,
        Err(error) => return Poll::Ready(Err(error)),
      }
    }
  }

  pub(super) fn reset_on_drop(&self) {
    close_with_reset(SockRef::from(&*self.socket));
  }

  fn send(&self, parts: &[IoSlice<'_>]) -> io::Result<usize> {
    let sent = rustix::io::retry_on_intr(|| match parts {
      [part] => rustix::net::send(&self.socket, part, FLAGS),
      parts => rustix::net::sendmsg(
        &self.socket,
        parts,
        &mut SendAncillaryBuffer::default(),
        FLAGS,
      ),
    });
    Ok(sent?)
  }

  pub(super) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    match &mut self.small {
      Some(small) => small.poll_flush(cx),
      None => Poll::Ready(Ok(())),
    }
  }

  pub(super) fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    if let Some(small) = &mut self.small {
      return small.poll_shutdown(cx);
    }
    Poll::Ready(match self.socket.shutdown(Shutdown::Write) {
      Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
      result => result,
    })
  }
}
