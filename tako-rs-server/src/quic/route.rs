//! Which worker of a listener owns a connection. The kernel picks a socket by the client's address,
//! so after an address change datagrams reach another worker. The connection IDs tako issues carry
//! the number of their worker, and the worker that gets a datagram of another hands it over.

use std::net::IpAddr;
use std::net::SocketAddr;
use std::net::UdpSocket;
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use quinn_proto::ConnectionId;
use quinn_proto::ConnectionIdGenerator;
use quinn_proto::EcnCodepoint;
use quinn_proto::EndpointConfig;
use quinn_proto::InvalidCid;
use quinn_proto::RandomConnectionIdGenerator;
use tokio::sync::Semaphore;

use super::udp::Datagram;
use super::wake::Ready;

/// Four random bytes, then the worker's number under a mask only this process can compute.
const ID_LEN: usize = 8;
/// What a worker takes from the others before it gets to run, about what a socket's buffer holds;
/// the rest is dropped, as from a full socket.
const INBOX_DATAGRAMS: usize = 1024;
const INBOX_BYTES: usize = 1 << 20;

/// One worker's place among the workers that serve a listener.
pub(crate) struct Seat {
  pub(super) endpoint: Arc<EndpointConfig>,
  pub(super) ready: Arc<Ready>,
  /// `None` for the only worker, which keeps quinn's own IDs.
  pub(super) router: Option<Router>,
  /// `max_connections` places, shared by the drivers of a multi-threaded server.
  pub(super) places: Option<Arc<Semaphore>>,
}

impl Seat {
  /// A seat for the worker of each of a listener's sockets, given in the order they were bound.
  /// `max_connections` holds for each, or for all together if they are `one_server`'s threads.
  pub(crate) fn for_sockets(
    sockets: &[UdpSocket],
    max_connections: Option<usize>,
    one_server: bool,
  ) -> Vec<Self> {
    let places = || max_connections.map(|max| Arc::new(Semaphore::new(max)));
    let together = one_server.then(places);
    // Shared, so a worker can answer for one that has stopped with a reset the client believes.
    let shared = EndpointConfig::default();
    let key = Key::random();
    let workers = sockets.len();
    #[cfg(target_os = "linux")]
    if workers > 1
      && let Err(error) = super::steer::attach(sockets, key.0)
    {
      tracing::debug!("QUIC clients that move cost their workers a hand-over: {error}");
    }
    let readies = (0..workers)
      .map(|_| Arc::default())
      .collect::<Arc<[Arc<Ready>]>>();
    (0..)
      .zip(readies.iter())
      .map(|(own, ready)| {
        let mut endpoint = shared.clone();
        let router = (workers > 1).then(|| {
          let ids = Ids { key, own, workers };
          endpoint.cid_generator(move || Box::new(ids));
          Router {
            key,
            own,
            workers: Arc::clone(&readies),
            last: None,
          }
        });
        Self {
          endpoint: Arc::new(endpoint),
          ready: Arc::clone(ready),
          router,
          places: together.clone().unwrap_or_else(places),
        }
      })
      .collect()
  }
}

/// Finds the datagrams one worker received for another.
pub(super) struct Router {
  key: Key,
  own: u32,
  workers: Arc<[Arc<Ready>]>,
  /// The last ID that stayed here: datagrams of one connection come in runs.
  last: Option<u64>,
}

impl Router {
  /// Gives `datagram` to the worker its connection ID names; `false` if it is for this one, or
  /// for nobody.
  pub(super) fn hand_over(&mut self, datagram: &Datagram) -> bool {
    let id = connection_id(&datagram.data);
    if id.is_none() || id == self.last {
      return false;
    }
    let moved = id
      .map(|id| self.key.worker(id))
      .filter(|&worker| worker != self.own)
      .and_then(|worker| self.workers.get(worker as usize))
      .is_some_and(|worker| worker.hand_over(datagram));
    if !moved {
      self.last = id;
    }
    moved
  }
}

impl Drop for Router {
  fn drop(&mut self) {
    self.workers[self.own as usize].close();
  }
}

/// The connection ID of a short header or a Handshake packet, the only ones a client sends to an
/// address that may have changed; an Initial's is the client's own choice.
fn connection_id(datagram: &[u8]) -> Option<u64> {
  let at = match datagram.first()? {
    first if first & 0x80 == 0 => 1,
    first if first & 0x30 == 0x20 && usize::from(*datagram.get(5)?) == ID_LEN => 6,
    _ => return None,
  };
  let id = datagram.get(at..at + ID_LEN)?;
  id.try_into().ok().map(u64::from_be_bytes)
}

/// Masks worker numbers, so an observer cannot tell that two IDs belong to one connection
/// (RFC 9000, section 5.1).
#[derive(Clone, Copy)]
struct Key([u32; 2]);

impl Key {
  fn random() -> Self {
    Self([random(), random()])
  }

  fn issue(self, nonce: u32, worker: u32) -> u64 {
    u64::from(nonce) << 32 | u64::from(self.mask(nonce) ^ worker)
  }

  /// The worker that issued `id`, or a random number for an ID that none did.
  fn worker(self, id: u64) -> u32 {
    self.mask((id >> 32) as u32) ^ id as u32
  }

  /// HalfSipHash-1-3 of `nonce`, less the block with the length, which is the same for all.
  fn mask(self, nonce: u32) -> u32 {
    let Self([k0, k1]) = self;
    let mut v = [k0, k1, k0 ^ 0x6c79_6765, k1 ^ 0x7465_6462 ^ nonce];
    sip_round(&mut v);
    v[0] ^= nonce;
    v[2] ^= 0xff;
    for _ in 0..3 {
      sip_round(&mut v);
    }
    v[1] ^ v[3]
  }
}

fn sip_round([a, b, c, d]: &mut [u32; 4]) {
  *a = a.wrapping_add(*b);
  *b = b.rotate_left(5) ^ *a;
  *a = a.rotate_left(16);
  *c = c.wrapping_add(*d);
  *d = d.rotate_left(8) ^ *c;
  *a = a.wrapping_add(*d);
  *d = d.rotate_left(7) ^ *a;
  *c = c.wrapping_add(*b);
  *b = b.rotate_left(13) ^ *c;
  *c = c.rotate_left(16);
}

fn random() -> u32 {
  let bytes = RandomConnectionIdGenerator::new(4).generate_cid();
  u32::from_be_bytes((*bytes).try_into().expect("asked for four bytes"))
}

#[derive(Clone, Copy)]
struct Ids {
  key: Key,
  own: u32,
  workers: usize,
}

impl ConnectionIdGenerator for Ids {
  fn generate_cid(&mut self) -> ConnectionId {
    ConnectionId::new(&self.key.issue(random(), self.own).to_be_bytes())
  }

  /// Accepts the IDs of every worker, as one that has stopped leaves its resets to the others.
  fn validate(&self, id: &ConnectionId) -> Result<(), InvalidCid> {
    let id = <[u8; ID_LEN]>::try_from(&**id).map_err(|_| InvalidCid)?;
    let worker = self.key.worker(u64::from_be_bytes(id));
    if (worker as usize) < self.workers {
      Ok(())
    } else {
      Err(InvalidCid)
    }
  }

  fn cid_len(&self) -> usize {
    ID_LEN
  }

  fn cid_lifetime(&self) -> Option<Duration> {
    None
  }
}

/// Datagrams the other workers got for this one, copied into one buffer: a slice would pin the
/// receive batch it was cut from.
#[derive(Default)]
pub(super) struct Inbox {
  data: BytesMut,
  heads: Vec<Head>,
}

struct Head {
  from: SocketAddr,
  to: Option<IpAddr>,
  ecn: Option<EcnCodepoint>,
  len: usize,
}

impl Inbox {
  pub(super) fn push(&mut self, datagram: &Datagram) {
    let len = datagram.data.len();
    if self.heads.len() < INBOX_DATAGRAMS && self.data.len() + len <= INBOX_BYTES {
      self.data.extend_from_slice(&datagram.data);
      self.heads.push(Head {
        from: datagram.from,
        to: datagram.to,
        ecn: datagram.ecn,
        len,
      });
    }
  }

  pub(super) fn into_datagrams(mut self) -> impl Iterator<Item = Datagram> {
    self.heads.into_iter().map(move |head| Datagram {
      from: head.from,
      to: head.to,
      ecn: head.ecn,
      data: self.data.split_to(head.len),
    })
  }
}
