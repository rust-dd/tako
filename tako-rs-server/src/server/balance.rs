//! Moves accepted connections to the worker with the fewest live connections, on either runtime.

use std::cell::Cell;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::serve::Peer;

#[cfg(feature = "compio")]
pub(crate) mod on_compio;
pub(crate) mod on_tokio;

/// Windows has no `SO_REUSEPORT`, and accepting on one socket from several threads can block one of
/// them there. So the first worker accepts for all.
pub(crate) const FIRST_ACCEPTS: bool = cfg!(windows);

/// An accepted connection on its way to another worker, already counted there.
type Handoff = (std::net::TcpStream, SocketAddr, LiveConnection);

/// A runtime's TCP stream, which crosses to another worker as a std socket.
trait Movable: Sized {
  fn detach(self) -> io::Result<std::net::TcpStream>;

  /// Registers `stream` with the runtime of the calling thread.
  fn attach(stream: std::net::TcpStream) -> io::Result<Self>;
}

/// Up to this many workers an accept compares its worker with every other; with more, with a
/// rotating set of this many less one, so it reads a few counts rather than one per worker.
const COMPARED: usize = 8;

/// One worker's count of live connections: the references to it beyond the balancer's own.
/// Aligned so that no other worker's count shares its cache line.
#[repr(align(128))]
#[derive(Default)]
struct Count;

/// Live connection counts and inboxes shared by every worker.
pub(crate) struct Balancer {
  counts: Box<[Arc<Count>]>,
  inboxes: Box<[mpsc::UnboundedSender<Handoff>]>,
}

/// One worker's handle on the shared balancer.
pub(crate) struct WorkerBalance {
  balancer: Arc<Balancer>,
  inbox: mpsc::UnboundedReceiver<Handoff>,
  worker: usize,
  /// Where the next comparison starts, so the compared workers rotate.
  cursor: Cell<usize>,
}

impl Balancer {
  pub(crate) fn for_workers(workers: usize) -> Vec<WorkerBalance> {
    let (senders, receivers): (Vec<_>, Vec<_>) =
      (0..workers).map(|_| mpsc::unbounded_channel()).unzip();
    let balancer = Arc::new(Self {
      counts: (0..workers).map(|_| Arc::default()).collect(),
      inboxes: senders.into_boxed_slice(),
    });
    receivers
      .into_iter()
      .enumerate()
      .map(|(worker, inbox)| WorkerBalance {
        balancer: Arc::clone(&balancer),
        inbox,
        worker,
        cursor: Cell::new(worker),
      })
      .collect()
  }

  fn live(&self, worker: usize) -> usize {
    Arc::strong_count(&self.counts[worker]) - 1
  }

  /// Counts one more connection on `worker`.
  fn count(&self, worker: usize) -> LiveConnection {
    LiveConnection(Arc::clone(&self.counts[worker]))
  }

  /// Picks the worker that serves a connection `worker` accepted and counts it there: the
  /// least busy one compared when `worker` is ahead of it by more than an eighth.
  fn assign(&self, worker: usize, cursor: &Cell<usize>) -> (usize, LiveConnection) {
    let workers = self.counts.len();
    let own = self.live(worker);
    let least = if workers <= COMPARED {
      (0..workers)
        .filter(|&other| other != worker)
        .map(|other| (other, self.live(other)))
        .min_by_key(|&(_, live)| live)
    } else {
      let start = cursor.get();
      cursor.set(start.wrapping_add(COMPARED - 1));
      (0..COMPARED - 1)
        .map(|step| (worker + 1 + (start + step) % (workers - 1)) % workers)
        .map(|other| (other, self.live(other)))
        .min_by_key(|&(_, live)| live)
    };
    let target = match least {
      Some((other, live)) if own > live + live / 8 => other,
      _ => worker,
    };
    (target, self.count(target))
  }

  /// Sends a connection to `target`, returning it if that worker has stopped.
  fn hand_off(&self, target: usize, handoff: Handoff) -> Result<(), Handoff> {
    self.inboxes[target].send(handoff).map_err(|error| error.0)
  }
}

impl WorkerBalance {
  /// Whether this worker accepts connections, or only takes those of the first one.
  fn accepts(&self) -> bool {
    !FIRST_ACCEPTS || self.worker == 0
  }

  /// Keeps a connection this worker accepted, or hands it to a less busy worker and returns
  /// `None`.
  fn keep_or_hand_off<S: Movable>(
    &self,
    stream: S,
    peer: SocketAddr,
  ) -> Option<(S, Peer, LiveConnection)> {
    let (balancer, worker) = (&self.balancer, self.worker);
    let (target, live) = balancer.assign(worker, &self.cursor);
    if target == worker {
      return Some((stream, Peer::tcp(peer), live));
    }
    let stream = match stream.detach() {
      Ok(stream) => stream,
      Err(error) => {
        tracing::debug!("worker {worker}: could not detach {peer} for hand-off: {error}");
        return None;
      }
    };
    self.adopt(self.send(target, (stream, peer, live))?)
  }

  /// [`Self::keep_or_hand_off`] for a stream that no runtime has registered yet.
  #[cfg(all(windows, feature = "compio"))]
  fn place<S: Movable>(
    &self,
    stream: std::net::TcpStream,
    peer: SocketAddr,
  ) -> Option<(S, Peer, LiveConnection)> {
    let (target, live) = self.balancer.assign(self.worker, &self.cursor);
    if target == self.worker {
      return self.adopt((stream, peer, live));
    }
    self.adopt(self.send(target, (stream, peer, live))?)
  }

  /// Hands a connection to `target`, or returns it to be served here if that worker has stopped.
  fn send(&self, target: usize, handoff: Handoff) -> Option<Handoff> {
    let (stream, peer, _) = self.balancer.hand_off(target, handoff).err()?;
    Some((stream, peer, self.balancer.count(self.worker)))
  }

  /// Serves a connection another worker handed to this one, on this worker's runtime.
  fn adopt<S: Movable>(&self, (stream, peer, live): Handoff) -> Option<(S, Peer, LiveConnection)> {
    match S::attach(stream) {
      Ok(stream) => Some((stream, Peer::tcp(peer), live)),
      Err(error) => {
        tracing::debug!("worker {}: could not adopt {peer}: {error}", self.worker);
        None
      }
    }
  }
}

/// Counts one connection on the worker serving it for as long as the connection lives.
pub(crate) struct LiveConnection(#[allow(dead_code, reason = "held for its count")] Arc<Count>);

#[cfg(test)]
mod tests {
  use std::cell::Cell;

  use super::Balancer;

  #[test]
  fn assign_hands_off_only_when_the_accepting_worker_is_ahead() {
    let workers = Balancer::for_workers(3);
    let balancer = &workers[0].balancer;
    let cursor = Cell::new(0);
    let mut held = Vec::new();
    let picks: Vec<usize> = [0, 0, 0, 2, 2]
      .into_iter()
      .map(|worker| {
        let (target, live) = balancer.assign(worker, &cursor);
        held.push(live);
        target
      })
      .collect();
    assert_eq!(picks, [0, 1, 2, 2, 0]);
  }

  #[test]
  fn released_connections_free_up_their_worker() {
    let workers = Balancer::for_workers(2);
    let balancer = &workers[0].balancer;
    let cursor = Cell::new(0);
    let (first, kept) = balancer.assign(0, &cursor);
    assert_eq!(first, 0);
    let (second, moved) = balancer.assign(0, &cursor);
    assert_eq!(second, 1);
    drop(moved);
    assert_eq!(balancer.assign(0, &cursor).0, 1);
    drop(kept);
  }
}
