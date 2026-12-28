//! The driver's UDP socket: GRO receive batches and GSO sends through `quinn-udp`, on the runtime's
//! readiness; compio's own UDP socket would take one datagram per operation.

use std::io;
use std::io::IoSliceMut;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use bytes::BytesMut;
use quinn_proto::EcnCodepoint;
use quinn_udp::BATCH_SIZE;
use quinn_udp::RecvMeta;
use quinn_udp::UdpSockRef;
use quinn_udp::UdpSocketState;
use tako_rs_core::rt;

/// The most one GRO receive holds: the kernel coalesces into at most 64 KiB.
const RECV_SLOT: usize = 1 << 16;
/// The most one GSO send takes: a 64 KiB IP packet less its IPv4 and UDP headers.
const MAX_SEND: usize = 65_507;

/// A UDP socket the runtime reports readiness for.
pub(crate) trait Socket {
  /// Runs `op` once the socket is ready for it, until it stops failing with `WouldBlock`.
  fn poll_io<R>(
    &self,
    cx: &mut Context<'_>,
    write: bool,
    op: impl FnMut(UdpSockRef<'_>) -> io::Result<R>,
  ) -> Poll<io::Result<R>>;

  fn socket(&self) -> UdpSockRef<'_>;

  fn local_addr(&self) -> io::Result<SocketAddr>;
}

pub(crate) struct TokioSocket(tokio::net::UdpSocket);

impl TokioSocket {
  /// Must run inside the Tokio runtime that drives it.
  pub(crate) fn new(socket: std::net::UdpSocket) -> io::Result<Self> {
    socket.set_nonblocking(true)?;
    tokio::net::UdpSocket::from_std(socket).map(Self)
  }
}

impl Socket for TokioSocket {
  fn poll_io<R>(
    &self,
    cx: &mut Context<'_>,
    write: bool,
    mut op: impl FnMut(UdpSockRef<'_>) -> io::Result<R>,
  ) -> Poll<io::Result<R>> {
    let interest = if write {
      tokio::io::Interest::WRITABLE
    } else {
      tokio::io::Interest::READABLE
    };
    let spent = rt::is_spent();
    loop {
      ready!(rt::poll_past_budget(spent, cx, |cx| {
        if write {
          self.0.poll_send_ready(cx)
        } else {
          self.0.poll_recv_ready(cx)
        }
      }))?;
      match self.0.try_io(interest, || op((&self.0).into())) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        result => return Poll::Ready(result),
      }
    }
  }

  fn socket(&self) -> UdpSockRef<'_> {
    (&self.0).into()
  }

  fn local_addr(&self) -> io::Result<SocketAddr> {
    self.0.local_addr()
  }
}

#[cfg(feature = "compio")]
pub(crate) struct CompioSocket(compio::runtime::fd::PollFd<socket2::Socket>);

#[cfg(feature = "compio")]
impl CompioSocket {
  pub(crate) fn new(socket: std::net::UdpSocket) -> io::Result<Self> {
    socket.set_nonblocking(true)?;
    // On Windows, compio polls this type and not the one of std.
    compio::runtime::fd::PollFd::new(socket2::Socket::from(socket)).map(Self)
  }
}

#[cfg(feature = "compio")]
impl Socket for CompioSocket {
  fn poll_io<R>(
    &self,
    cx: &mut Context<'_>,
    write: bool,
    mut op: impl FnMut(UdpSockRef<'_>) -> io::Result<R>,
  ) -> Poll<io::Result<R>> {
    loop {
      match op((&*self.0).into()) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
          if write {
            ready!(self.0.poll_write_ready(cx))?;
          } else {
            ready!(self.0.poll_read_ready(cx))?;
          }
        }
        result => return Poll::Ready(result),
      }
    }
  }

  fn socket(&self) -> UdpSockRef<'_> {
    (&*self.0).into()
  }

  fn local_addr(&self) -> io::Result<SocketAddr> {
    let addr = self.0.local_addr()?.as_socket();
    addr.ok_or_else(|| io::ErrorKind::Unsupported.into())
  }
}

/// One received datagram, a slice of the copy of its GRO batch.
pub(super) struct Datagram {
  pub(super) from: SocketAddr,
  pub(super) to: Option<IpAddr>,
  pub(super) ecn: Option<EcnCodepoint>,
  pub(super) data: BytesMut,
}

pub(super) struct Udp {
  state: UdpSocketState,
  recv: Box<[u8]>,
  metas: [RecvMeta; BATCH_SIZE],
  /// What `poll_transmit` writes and `send` reads.
  pub(super) out: Vec<u8>,
  /// A transmit the full socket refused, kept in `out` until it is writable again.
  held: Option<quinn_proto::Transmit>,
}

impl Udp {
  pub(super) fn new(socket: &impl Socket) -> io::Result<Self> {
    Ok(Self {
      state: UdpSocketState::new(socket.socket())?,
      recv: vec![0; RECV_SLOT * BATCH_SIZE].into_boxed_slice(),
      metas: [RecvMeta::default(); BATCH_SIZE],
      out: Vec::new(),
      held: None,
    })
  }

  pub(super) fn may_fragment(&self) -> bool {
    self.state.may_fragment()
  }

  /// How many datagrams of up to `mtu` bytes one send takes, 1 without GSO.
  pub(super) fn max_segments(&self, mtu: u16) -> usize {
    let fitting = MAX_SEND / usize::from(mtu);
    self.state.max_gso_segments().min(fitting)
  }

  /// Receives one batch into `into`, with one copy per GRO batch as quinn's endpoint makes.
  pub(super) fn recv(
    &mut self,
    socket: &impl Socket,
    cx: &mut Context<'_>,
    into: &mut Vec<Datagram>,
  ) -> Poll<io::Result<()>> {
    let Self {
      state, recv, metas, ..
    } = self;
    let mut slots = recv.chunks_mut(RECV_SLOT);
    let mut iovs: [IoSliceMut<'_>; BATCH_SIZE] =
      std::array::from_fn(|_| IoSliceMut::new(slots.next().expect("one slot per message")));
    let count = ready!(socket.poll_io(cx, false, |sock| state.recv(
      sock,
      &mut iovs,
      &mut metas[..]
    )))?;
    for (meta, iov) in metas.iter().zip(&iovs).take(count) {
      let mut data = BytesMut::from(&iov[..meta.len]);
      while !data.is_empty() {
        into.push(Datagram {
          from: meta.addr,
          to: meta.dst_ip,
          ecn: meta.ecn.and_then(|ecn| EcnCodepoint::from_bits(ecn as u8)),
          data: data.split_to(meta.stride.min(data.len())),
        });
      }
    }
    Poll::Ready(Ok(()))
  }

  /// Sends `transmit` out of `out`; `false` when the socket is full and it is held.
  pub(super) fn send(
    &mut self,
    socket: &impl Socket,
    cx: &mut Context<'_>,
    transmit: quinn_proto::Transmit,
  ) -> bool {
    let sent = socket.poll_io(cx, true, |sock| {
      self.state.send(sock, &udp_transmit(&transmit, &self.out))
    });
    match sent {
      Poll::Pending => {
        self.held = Some(transmit);
        false
      }
      // A lost datagram is QUIC's to recover.
      Poll::Ready(result) => {
        if let Err(error) = result {
          tracing::debug!("QUIC datagram not sent: {error}");
        }
        true
      }
    }
  }

  /// Retries a held transmit; `true` once nothing is held.
  pub(super) fn flush(&mut self, socket: &impl Socket, cx: &mut Context<'_>) -> bool {
    match self.held.take() {
      Some(transmit) => self.send(socket, cx, transmit),
      None => true,
    }
  }

  pub(super) fn is_held(&self) -> bool {
    self.held.is_some()
  }

  /// Sends a stateless response of the endpoint from `buf`, or drops it when the socket is full;
  /// the peer retries.
  pub(super) fn respond(
    &self,
    socket: &impl Socket,
    cx: &mut Context<'_>,
    buf: &[u8],
    transmit: &quinn_proto::Transmit,
  ) {
    let _ = socket.poll_io(cx, true, |sock| {
      self.state.send(sock, &udp_transmit(transmit, buf))
    });
  }
}

fn udp_transmit<'a>(transmit: &quinn_proto::Transmit, buf: &'a [u8]) -> quinn_udp::Transmit<'a> {
  quinn_udp::Transmit {
    destination: transmit.destination,
    ecn: transmit
      .ecn
      .and_then(|ecn| quinn_udp::EcnCodepoint::from_bits(ecn as u8)),
    contents: &buf[..transmit.size],
    segment_size: transmit.segment_size,
    src_ip: transmit.src_ip,
  }
}
