//! Moves accepted connections to the worker with the fewest live connections, on either runtime.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use tokio::sync::mpsc;

use crate::serve::Peer;

#[cfg(feature = "compio")]
mod on_compio;
#[cfg(not(feature = "compio"))]
mod on_tokio;

#[cfg(feature = "compio")]
pub(crate) use on_compio::Balanced;
#[cfg(not(feature = "compio"))]
pub(crate) use on_tokio::Balanced;

/// An accepted connection on its way to another worker.
type Handoff = (std::net::TcpStream, SocketAddr);

/// A runtime's TCP stream, which crosses to another worker as a std socket.
trait Movable: Sized {
  fn detach(self) -> io::Result<std::net::TcpStream>;

  /// Registers `stream` with the runtime of the calling thread.
  fn attach(stream: std::net::TcpStream) -> io::Result<Self>;
}

/// Live connection counts and inboxes shared by every worker.
pub(crate) struct Balancer {
  live: Box<[AtomicUsize]>,
  inboxes: Box<[mpsc::UnboundedSender<Handoff>]>,
}

/// One worker's handle on the shared balancer.
pub(crate) struct WorkerBalance {
  balancer: Arc<Balancer>,
  inbox: mpsc::UnboundedReceiver<Handoff>,
  worker: usize,
}

impl Balancer {
  pub(crate) fn for_workers(workers: usize) -> Vec<WorkerBalance> {
    let (senders, receivers): (Vec<_>, Vec<_>) =
      (0..workers).map(|_| mpsc::unbounded_channel()).unzip();
    let balancer = Arc::new(Self {
      live: (0..workers).map(|_| AtomicUsize::new(0)).collect(),
      inboxes: senders.into_boxed_slice(),
    });
    receivers
      .into_iter()
      .enumerate()
      .map(|(worker, inbox)| WorkerBalance {
        balancer: Arc::clone(&balancer),
        inbox,
        worker,
      })
      .collect()
  }

  /// Picks the worker that serves a connection `worker` accepted and counts it there.
  fn assign(&self, worker: usize) -> usize {
    let (least, least_live) = self
      .live
      .iter()
      .enumerate()
      .map(|(index, live)| (index, live.load(Ordering::Relaxed)))
      .min_by_key(|&(_, live)| live)
      .unwrap_or((worker, 0));
    let target = if least_live < self.live[worker].load(Ordering::Relaxed) {
      least
    } else {
      worker
    };
    self.live[target].fetch_add(1, Ordering::Relaxed);
    target
  }

  /// Sends a connection to `target`, returning it if that worker has stopped.
  fn hand_off(&self, target: usize, handoff: Handoff) -> Result<(), Handoff> {
    self.inboxes[target].send(handoff).map_err(|error| error.0)
  }

  /// Moves one counted connection from `from` to `to`.
  fn reassign(&self, from: usize, to: usize) {
    self.release(from);
    self.live[to].fetch_add(1, Ordering::Relaxed);
  }

  /// Uncounts a connection that `worker` will not serve.
  fn release(&self, worker: usize) {
    self.live[worker].fetch_sub(1, Ordering::Relaxed);
  }
}

impl WorkerBalance {
  /// Keeps a connection this worker accepted, or hands it to a less busy worker and returns
  /// `None`.
  fn keep_or_hand_off<S: Movable>(
    &self,
    stream: S,
    peer: SocketAddr,
  ) -> Option<(S, Peer, LiveConnection)> {
    let (balancer, worker) = (&self.balancer, self.worker);
    let target = balancer.assign(worker);
    if target == worker {
      return Some((stream, Peer::Tcp(peer), self.live()));
    }
    let stream = match stream.detach() {
      Ok(stream) => stream,
      Err(error) => {
        balancer.release(target);
        tracing::debug!("worker {worker}: could not detach {peer} for hand-off: {error}");
        return None;
      }
    };
    let Err((stream, _)) = balancer.hand_off(target, (stream, peer)) else {
      return None;
    };
    balancer.reassign(target, worker);
    self.adopt((stream, peer))
  }

  /// Serves a connection another worker handed to this one, on this worker's runtime.
  fn adopt<S: Movable>(&self, (stream, peer): Handoff) -> Option<(S, Peer, LiveConnection)> {
    let live = self.live();
    match S::attach(stream) {
      Ok(stream) => Some((stream, Peer::Tcp(peer), live)),
      Err(error) => {
        tracing::debug!("worker {}: could not adopt {peer}: {error}", self.worker);
        None
      }
    }
  }

  /// Takes over the count [`Balancer::assign`] recorded for this worker.
  fn live(&self) -> LiveConnection {
    LiveConnection {
      balancer: Arc::clone(&self.balancer),
      worker: self.worker,
    }
  }
}

/// Keeps a worker's live count accurate for the lifetime of one connection.
pub(crate) struct LiveConnection {
  balancer: Arc<Balancer>,
  worker: usize,
}

impl Drop for LiveConnection {
  fn drop(&mut self) {
    self.balancer.release(self.worker);
  }
}

#[cfg(test)]
mod tests {
  use super::Balancer;

  #[test]
  fn assign_hands_off_only_when_the_accepting_worker_is_ahead() {
    let workers = Balancer::for_workers(3);
    let balancer = &workers[0].balancer;
    let picks: Vec<usize> = [0, 0, 0, 2, 2]
      .into_iter()
      .map(|worker| balancer.assign(worker))
      .collect();
    assert_eq!(picks, [0, 1, 2, 2, 0]);
  }

  #[test]
  fn released_connections_free_up_their_worker() {
    let workers = Balancer::for_workers(2);
    let balancer = &workers[0].balancer;
    assert_eq!(balancer.assign(0), 0);
    assert_eq!(balancer.assign(0), 1);
    balancer.release(1);
    assert_eq!(balancer.assign(0), 1);
  }
}
