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
use crate::server::backend::Compio;
use crate::server::backend::sealed::Sealed;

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

#[cfg(not(windows))]
type Accepted = TcpStream;
#[cfg(windows)]
type Accepted = std::net::TcpStream;

#[cfg(not(windows))]
async fn accept(listener: Rc<TcpListener>) -> io::Result<(Accepted, SocketAddr)> {
  listener.accept().await
}

/// Compio's own accept binds the new socket to this worker's completion port, from which it could
/// not move to another worker any more.
#[cfg(windows)]
async fn accept(listener: Rc<TcpListener>) -> io::Result<(Accepted, SocketAddr)> {
  use compio::buf::BufResult;
  use compio_driver::ToSharedFd;
  use compio_driver::op::Accept;
  use socket2::Domain;
  use socket2::Protocol;
  use socket2::Socket;
  use socket2::Type;

  let domain = Domain::for_address(listener.local_addr()?);
  let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
  let accept = Accept::new(listener.to_shared_fd(), socket);
  let BufResult(accepted, accept) = compio::runtime::submit(accept).await;
  accepted?;
  accept.update_context()?;
  let (socket, peer) = accept.into_addr()?;
  let peer = peer.as_socket().ok_or(io::ErrorKind::InvalidData)?;
  let _ = socket.set_tcp_nodelay(true);
  Ok((socket.into(), peer))
}

/// A worker's listener that keeps or hands off what it accepts and takes what others hand it.
/// Its accept outlives each call: a dropped completion-based accept can close a taken connection.
pub(crate) struct Balanced {
  /// `None` on a worker that leaves accepting to the first one.
  listener: Option<Rc<TcpListener>>,
  accepting: Option<LocalBoxFuture<'static, io::Result<(Accepted, SocketAddr)>>>,
  balance: WorkerBalance,
  label: String,
}

impl Balanced {
  pub(crate) fn new(listener: std::net::TcpListener, balance: WorkerBalance) -> io::Result<Self> {
    let label = listener.local_addr()?.to_string();
    let accepts = Compio::SHARES_SOCKETS || balance.worker == 0;
    let listener = accepts.then(|| TcpListener::from_std(listener));
    Ok(Self {
      listener: listener.transpose()?.map(Rc::new),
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
      if self.accepting.is_none()
        && let Some(listener) = &self.listener
      {
        self.accepting = Some(Box::pin(accept(Rc::clone(listener))));
      }
      let (accepting, inbox) = (&mut self.accepting, &mut self.balance.inbox);
      // Handed-over connections go first, so a stream of local accepts cannot starve them.
      let next = std::future::poll_fn(|cx| {
        if let Poll::Ready(Some(handoff)) = inbox.poll_recv(cx) {
          return Poll::Ready(Either::Right(handoff));
        }
        match accepting {
          Some(accepting) => accepting.as_mut().poll(cx).map(Either::Left),
          None => Poll::Pending,
        }
      })
      .await;
      let connection = match next {
        Either::Left(accepted) => {
          self.accepting = None;
          let (stream, peer) = accepted?;
          #[cfg(not(windows))]
          let kept = self.balance.keep_or_hand_off(stream, peer);
          #[cfg(windows)]
          let kept = self.balance.place(stream, peer);
          kept
        }
        Either::Right(handoff) => self.balance.adopt(handoff),
      };
      if let Some(connection) = connection {
        return Ok(connection);
      }
    }
  }
}
