//! Sockets as the Tokio listeners accept them.

use std::fs::File;
use std::task::Context;
use std::task::Poll;

use tako_rs_core::server_support::Leased;
use tako_rs_core::server_support::SendFile;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use crate::serve::ResetOnDrop;
use crate::serve::close_with_reset;
#[cfg(feature = "http2")]
use crate::serve::sniff::Prefixed;

pub(crate) trait Socket:
  AsyncRead + AsyncWrite + ResetOnDrop + Unpin + Send + 'static
{
  /// See [`SendFile`].
  fn poll_send_file(
    &self,
    _cx: &mut Context<'_>,
    _file: &File,
    _start: u64,
    _len: usize,
  ) -> Poll<Option<usize>> {
    Poll::Ready(None)
  }
}

pub(super) fn send_file<S: Socket>() -> Option<SendFile<S>> {
  cfg!(target_os = "linux").then_some(S::poll_send_file)
}

#[cfg(target_os = "linux")]
macro_rules! send_file {
  () => {
    fn poll_send_file(
      &self,
      cx: &mut Context<'_>,
      file: &File,
      start: u64,
      len: usize,
    ) -> Poll<Option<usize>> {
      use std::io::ErrorKind;
      use std::os::fd::AsFd;

      loop {
        // A broken socket is left for a write to report.
        if std::task::ready!(self.poll_write_ready(cx)).is_err() {
          return Poll::Ready(None);
        }
        let mut sent = Some(0);
        let _ = self.try_io(tokio::io::Interest::WRITABLE, || {
          sent = tako_rs_core::server_support::send_cached(file, start, len, self.as_fd());
          // A partial send means a full socket, so the next one waits for the kernel's word.
          match sent {
            Some(sent) if sent < len => Err(ErrorKind::WouldBlock.into()),
            _ => Ok(()),
          }
        });
        if sent != Some(0) {
          return Poll::Ready(sent);
        }
      }
    }
  };
}

impl ResetOnDrop for tokio::net::TcpStream {
  fn reset_on_drop(&self) {
    close_with_reset(socket2::SockRef::from(self));
  }
}

// These have no resets.
#[cfg(unix)]
impl ResetOnDrop for tokio::net::UnixStream {
  fn reset_on_drop(&self) {}
}

#[cfg(all(target_os = "linux", feature = "vsock"))]
impl ResetOnDrop for tokio_vsock::VsockStream {
  fn reset_on_drop(&self) {}
}

impl Socket for tokio::net::TcpStream {
  #[cfg(target_os = "linux")]
  send_file!();
}

#[cfg(unix)]
impl Socket for tokio::net::UnixStream {
  #[cfg(target_os = "linux")]
  send_file!();
}

#[cfg(all(target_os = "linux", feature = "vsock"))]
impl Socket for tokio_vsock::VsockStream {}

impl<S: Socket, L: Send + 'static> Socket for Leased<S, L>
where
  Self: Unpin,
{
  fn poll_send_file(
    &self,
    cx: &mut Context<'_>,
    file: &File,
    start: u64,
    len: usize,
  ) -> Poll<Option<usize>> {
    self.get_ref().poll_send_file(cx, file, start, len)
  }
}

#[cfg(feature = "http2")]
impl<S: Socket> Socket for Prefixed<S> {
  fn poll_send_file(
    &self,
    cx: &mut Context<'_>,
    file: &File,
    start: u64,
    len: usize,
  ) -> Poll<Option<usize>> {
    self.get_ref().poll_send_file(cx, file, start, len)
  }
}
