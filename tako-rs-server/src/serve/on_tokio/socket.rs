//! Sockets as the Tokio listeners accept them.

use crate::serve::Connection;
use crate::serve::ResetOnDrop;
use crate::serve::close_with_reset;

#[cfg(target_os = "linux")]
macro_rules! send_file {
  () => {
    const SENDS_FILES: bool = true;

    fn poll_send_file(
      &self,
      cx: &mut std::task::Context<'_>,
      file: &std::fs::File,
      start: u64,
      len: usize,
    ) -> std::task::Poll<Option<usize>> {
      use std::io::ErrorKind;
      use std::os::fd::AsFd;
      use std::task::Poll;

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

impl Connection for tokio::net::TcpStream {
  #[cfg(target_os = "linux")]
  send_file!();
}

#[cfg(unix)]
impl Connection for tokio::net::UnixStream {
  #[cfg(target_os = "linux")]
  send_file!();
}

#[cfg(all(target_os = "linux", feature = "vsock"))]
impl Connection for tokio_vsock::VsockStream {}
