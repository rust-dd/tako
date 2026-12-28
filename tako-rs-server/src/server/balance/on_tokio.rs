//! The balanced listener of a Tokio worker.

use std::io;
use std::net::SocketAddr;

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
  /// `None` on a worker that leaves accepting to the first one.
  listener: Option<TcpListener>,
  balance: WorkerBalance,
  label: String,
}

impl Balanced {
  pub(crate) fn new(listener: std::net::TcpListener, balance: WorkerBalance) -> io::Result<Self> {
    let label = listener.local_addr()?.to_string();
    let listener = balance
      .accepts()
      .then(|| TcpListener::from_std(listener))
      .transpose()?;
    Ok(Self {
      listener,
      balance,
      label,
    })
  }
}

async fn accept(listener: Option<&TcpListener>) -> io::Result<(TcpStream, SocketAddr)> {
  match listener {
    Some(listener) => listener.accept().await,
    None => std::future::pending().await,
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
        accepted = accept(self.listener.as_ref()) => {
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
