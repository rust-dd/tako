//! The balanced listener of a Tokio worker.

use std::io;

use tokio::net::TcpListener;
use tokio::net::TcpStream;

use super::LiveConnection;
use super::Movable;
use super::WorkerBalance;
use crate::serve::Peer;

impl Movable for TcpStream {
  fn detach(self) -> io::Result<std::net::TcpStream> {
    self.into_std()
  }

  fn attach(stream: std::net::TcpStream) -> io::Result<Self> {
    Self::from_std(stream)
  }
}

/// A worker's listener that keeps or hands off what it accepts, and takes connections handed
/// to it.
pub(crate) struct Balanced {
  listener: TcpListener,
  balance: WorkerBalance,
  label: String,
}

impl Balanced {
  pub(crate) fn new(listener: TcpListener, balance: WorkerBalance) -> io::Result<Self> {
    let label = listener.local_addr()?.to_string();
    Ok(Self {
      listener,
      balance,
      label,
    })
  }
}

impl crate::serve::on_tokio::Listener for Balanced {
  type Stream = TcpStream;
  type Guard = LiveConnection;

  fn label(&self) -> String {
    self.label.clone()
  }

  fn kind(&self) -> &'static str {
    "tcp"
  }

  async fn accept(&mut self) -> io::Result<(TcpStream, Peer, LiveConnection)> {
    loop {
      tokio::select! {
        accepted = self.listener.accept() => {
          let (stream, peer) = accepted?;
          #[cfg(not(unix))]
          let _ = stream.set_nodelay(true);
          if let Some(kept) = self.balance.keep_or_hand_off(stream, peer) {
            return Ok(kept);
          }
        }
        Some(handoff) = self.balance.inbox.recv() => {
          if let Some(adopted) = self.balance.adopt(handoff) {
            return Ok(adopted);
          }
        }
      }
    }
  }
}
