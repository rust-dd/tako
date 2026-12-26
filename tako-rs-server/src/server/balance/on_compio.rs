//! The balanced listener of a compio worker.

use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::task::Poll;

use compio::buf::IntoInner;
use compio::net::TcpListener;
use compio::net::TcpStream;
use futures_util::future::Either;
use futures_util::future::LocalBoxFuture;

use super::LiveConnection;
use super::Movable;
use super::WorkerBalance;
use crate::serve::Peer;

impl Movable for TcpStream {
  fn detach(self) -> io::Result<std::net::TcpStream> {
    let socket = self.into_poll_fd()?.into_inner().try_unwrap();
    let socket = socket.map_err(|_| io::Error::other("the socket has I/O in flight"))?;
    Ok(socket.into())
  }

  fn attach(stream: std::net::TcpStream) -> io::Result<Self> {
    Self::from_std(stream)
  }
}

/// A worker's listener that keeps or hands off what it accepts and takes what others hand it.
/// Its accept outlives each call: a dropped completion-based accept can close a taken connection.
pub(crate) struct Balanced {
  listener: Rc<TcpListener>,
  accepting: Option<LocalBoxFuture<'static, io::Result<(TcpStream, SocketAddr)>>>,
  balance: WorkerBalance,
  label: String,
}

impl Balanced {
  pub(crate) fn new(listener: TcpListener, balance: WorkerBalance) -> io::Result<Self> {
    let label = listener.local_addr()?.to_string();
    Ok(Self {
      listener: Rc::new(listener),
      accepting: None,
      balance,
      label,
    })
  }
}

impl crate::serve::on_compio::Listener for Balanced {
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
      let listener = &self.listener;
      let accepting = self.accepting.get_or_insert_with(|| {
        let listener = Rc::clone(listener);
        Box::pin(async move { listener.accept().await })
      });
      let inbox = &mut self.balance.inbox;
      // Handed-over connections go first, so a stream of local accepts cannot starve them.
      let next = std::future::poll_fn(|cx| {
        if let Poll::Ready(Some(handoff)) = inbox.poll_recv(cx) {
          return Poll::Ready(Either::Right(handoff));
        }
        accepting.as_mut().poll(cx).map(Either::Left)
      })
      .await;
      let connection = match next {
        Either::Left(accepted) => {
          self.accepting = None;
          let (stream, peer) = accepted?;
          #[cfg(not(unix))]
          let _ = stream.set_nodelay(true);
          self.balance.keep_or_hand_off(stream, peer)
        }
        Either::Right(handoff) => self.balance.adopt(handoff),
      };
      if let Some(connection) = connection {
        return Ok(connection);
      }
    }
  }
}
