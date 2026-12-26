//! What the handles of a raw QUIC or WebTransport session share with the driver: the streams the
//! peer opened, datagrams both ways, and the streams the handles asked the driver to open.

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::future::poll_fn;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::task::Waker;

use bytes::Bytes;
use futures_util::future::Either;
use quinn_proto::Dir;
use quinn_proto::StreamId;
use tokio_util::sync::CancellationToken;

use super::stream::BidiStream;
use super::stream::Pump;
use super::stream::RecvStream;
use super::stream::SendStream;

/// Datagrams a session keeps for its reader; the oldest goes when one more arrives.
const DATAGRAM_QUEUE: usize = 64;

/// Bytes of datagrams a session keeps for the driver to send, each with its queue entry; past
/// this the oldest go. QUIC's own send queue, which they enter next, has the same limit.
const OUTGOING: usize = 1 << 20;

/// Why a datagram was not queued for sending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DatagramError {
  /// The session or its connection is closed.
  Closed,
  /// The datagram is larger than the connection takes now.
  TooLarge,
  /// The peer takes no datagrams.
  Unsupported,
}

impl fmt::Display for DatagramError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(match self {
      Self::Closed => "the session is closed",
      Self::TooLarge => "datagram too large for the connection",
      Self::Unsupported => "the peer does not take datagrams",
    })
  }
}

impl std::error::Error for DatagramError {}

pub(crate) struct Session {
  remote: SocketAddr,
  state: Mutex<State>,
  /// Wakes the driver for this session.
  driver: Waker,
  ended: CancellationToken,
  handler_done: AtomicBool,
}

#[derive(Default)]
struct State {
  bidi: VecDeque<BidiStream>,
  uni: VecDeque<RecvStream>,
  datagrams: VecDeque<Bytes>,
  waiters: Vec<Waker>,
  /// Datagrams for the driver to send.
  outgoing: VecDeque<Bytes>,
  outgoing_size: usize,
  opens: VecDeque<Arc<Open>>,
  max_datagram: Option<usize>,
}

/// A stream the session asked the driver to open.
struct Open {
  bidirectional: bool,
  result: Mutex<Opened>,
}

#[derive(Default)]
struct Opened {
  stream: Option<Handle>,
  waker: Option<Waker>,
}

enum Handle {
  Bidi(BidiStream),
  Send(SendStream),
  /// The connection went first.
  Lost,
}

impl Open {
  fn complete(&self, stream: Handle) {
    let mut result = self.result.lock().unwrap_or_else(PoisonError::into_inner);
    result.stream = Some(stream);
    if let Some(waker) = result.waker.take() {
      waker.wake();
    }
  }

  /// Whether the opener gave up waiting.
  fn is_abandoned(self: &Arc<Self>) -> bool {
    Arc::strong_count(self) == 1
  }
}

impl Session {
  pub(crate) fn new(quic: &mut quinn_proto::Connection, driver: Waker) -> Self {
    let state = State {
      max_datagram: quic.datagrams().max_size(),
      ..State::default()
    };
    Self {
      remote: quic.remote_address(),
      state: Mutex::new(state),
      driver,
      ended: CancellationToken::new(),
      handler_done: AtomicBool::new(false),
    }
  }

  fn lock(&self) -> MutexGuard<'_, State> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  pub(crate) fn remote(&self) -> SocketAddr {
    self.remote
  }

  /// Ends the session: accepts and reads return `None` once the queues are empty.
  pub(crate) fn end(&self) {
    self.ended.cancel();
    wake_all(&mut self.lock().waiters);
  }

  pub(crate) fn is_ended(&self) -> bool {
    self.ended.is_cancelled()
  }

  pub(crate) fn ended(&self) -> impl Future<Output = ()> + '_ {
    self.ended.cancelled()
  }

  pub(crate) fn wake_driver(&self) {
    self.driver.wake_by_ref();
  }

  pub(crate) fn handler_finished(&self) {
    self.handler_done.store(true, Ordering::Release);
    self.driver.wake_by_ref();
  }

  pub(crate) fn is_handler_done(&self) -> bool {
    self.handler_done.load(Ordering::Acquire)
  }

  pub(crate) async fn accept_bi(&self) -> Option<BidiStream> {
    self.next(|state| state.bidi.pop_front()).await
  }

  pub(crate) async fn accept_uni(&self) -> Option<RecvStream> {
    self.next(|state| state.uni.pop_front()).await
  }

  pub(crate) async fn read_datagram(&self) -> Option<Bytes> {
    self.next(|state| state.datagrams.pop_front()).await
  }

  pub(crate) async fn open_bi(&self) -> Option<BidiStream> {
    match self.open(true).await {
      Handle::Bidi(stream) => Some(stream),
      _ => None,
    }
  }

  pub(crate) async fn open_uni(&self) -> Option<SendStream> {
    match self.open(false).await {
      Handle::Send(stream) => Some(stream),
      _ => None,
    }
  }

  /// Queues `datagram` for the driver, which sends it as one QUIC datagram; the oldest queued
  /// ones make room for it.
  pub(crate) fn send_datagram(&self, datagram: Bytes) -> Result<(), DatagramError> {
    if self.is_ended() {
      return Err(DatagramError::Closed);
    }
    let mut state = self.lock();
    match state.max_datagram {
      Some(max) if datagram.len() <= max => {}
      Some(_) => return Err(DatagramError::TooLarge),
      None => return Err(DatagramError::Unsupported),
    }
    let idle = state.outgoing.is_empty();
    state.outgoing_size += queued_size(&datagram);
    state.outgoing.push_back(datagram);
    while state.outgoing_size > OUTGOING
      && let Some(oldest) = state.outgoing.pop_front()
    {
      state.outgoing_size -= queued_size(&oldest);
    }
    drop(state);
    if idle {
      self.driver.wake_by_ref();
    }
    Ok(())
  }

  /// Takes what `take` finds in the session's queues, or `None` once the session ended.
  fn next<T>(
    &self,
    mut take: impl FnMut(&mut State) -> Option<T>,
  ) -> impl Future<Output = Option<T>> {
    poll_fn(move |cx| {
      let mut state = self.lock();
      if let Some(item) = take(&mut state) {
        return Poll::Ready(Some(item));
      }
      if self.is_ended() {
        return Poll::Ready(None);
      }
      if !state
        .waiters
        .iter()
        .any(|waker| waker.will_wake(cx.waker()))
      {
        state.waiters.push(cx.waker().clone());
      }
      Poll::Pending
    })
  }

  async fn open(&self, bidirectional: bool) -> Handle {
    if self.is_ended() {
      return Handle::Lost;
    }
    let open = Arc::new(Open {
      bidirectional,
      result: Mutex::default(),
    });
    self.lock().opens.push_back(Arc::clone(&open));
    self.driver.wake_by_ref();
    let opened = poll_fn(|cx| {
      let mut result = open.result.lock().unwrap_or_else(PoisonError::into_inner);
      if let Some(stream) = result.stream.take() {
        return Poll::Ready(stream);
      }
      result.waker = Some(cx.waker().clone());
      Poll::Pending
    });
    let ended = std::pin::pin!(self.ended.cancelled());
    match futures_util::future::select(std::pin::pin!(opened), ended).await {
      Either::Left((stream, _)) => stream,
      Either::Right(_) => Handle::Lost,
    }
  }

  /// A stream the peer opened joins the session's queue; its pump, while it has work left.
  pub(crate) fn accept(
    &self,
    quic: &mut quinn_proto::Connection,
    id: StreamId,
    rest: &[u8],
    waker: Waker,
  ) -> Option<Pump> {
    let mut pump = Pump::accepted(id, rest, waker);
    let mut state = self.lock();
    if id.dir() == Dir::Bi {
      state.bidi.push_back(pump.bidi());
    } else {
      state.uni.push_back(pump.recv());
    }
    wake_all(&mut state.waiters);
    drop(state);
    (!pump.pump(quic, id)).then_some(pump)
  }

  pub(crate) fn push_datagram(&self, payload: Bytes) {
    let mut state = self.lock();
    if state.datagrams.len() == DATAGRAM_QUEUE {
      state.datagrams.pop_front();
    }
    state.datagrams.push_back(payload);
    wake_all(&mut state.waiters);
  }

  /// Sends the datagrams the handles queued and opens the streams they asked for, each starting
  /// with `header`; `keep` takes the pump of every opened stream with work left.
  pub(crate) fn drive(
    &self,
    quic: &mut quinn_proto::Connection,
    header: impl Fn(bool) -> Option<Bytes>,
    waker: impl Fn(StreamId) -> Waker,
    mut keep: impl FnMut(StreamId, Pump),
  ) {
    let (datagrams, mut opens) = {
      let mut state = self.lock();
      state.max_datagram = quic.datagrams().max_size();
      state.outgoing_size = 0;
      (
        std::mem::take(&mut state.outgoing),
        std::mem::take(&mut state.opens),
      )
    };
    for datagram in datagrams {
      let _ = quic.datagrams().send(datagram, true);
    }
    while let Some(open) = opens.pop_front() {
      if open.is_abandoned() {
        continue;
      }
      let bidi = open.bidirectional;
      let Some(id) = quic.streams().open(if bidi { Dir::Bi } else { Dir::Uni }) else {
        // Retried once the peer allows more streams.
        opens.push_front(open);
        let mut state = self.lock();
        opens.append(&mut state.opens);
        state.opens = opens;
        return;
      };
      let mut pump = Pump::opened(id, header(bidi), waker(id));
      let handle = if bidi {
        Handle::Bidi(pump.bidi())
      } else {
        Handle::Send(pump.send())
      };
      if !pump.pump(quic, id) {
        keep(id, pump);
      }
      open.complete(handle);
    }
  }

  /// Drops the streams nobody accepted, so their pumps can finish them.
  pub(crate) fn discard(&self) {
    let queued = {
      let mut state = self.lock();
      (
        std::mem::take(&mut state.bidi),
        std::mem::take(&mut state.uni),
      )
    };
    drop(queued);
  }

  /// The connection is gone: the session ends and every pending open fails.
  pub(crate) fn lose(&self) {
    self.end();
    let opens = std::mem::take(&mut self.lock().opens);
    for open in opens {
      open.complete(Handle::Lost);
    }
  }
}

/// An empty datagram counts too, so any number of them stays bounded.
fn queued_size(datagram: &Bytes) -> usize {
  datagram.len() + size_of::<Bytes>()
}

fn wake_all(waiters: &mut Vec<Waker>) {
  for waker in waiters.drain(..) {
    waker.wake();
  }
}
