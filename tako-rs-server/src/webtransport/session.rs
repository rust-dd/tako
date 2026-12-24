use std::collections::VecDeque;
use std::future::Future;
use std::future::poll_fn;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::task::Waker;

use bytes::Bytes;
use bytes::BytesMut;
use futures_util::future::Either;
use tako_rs_core::types::BoxError;
use tokio_util::sync::CancellationToken;

use super::BidiStream;
use super::RecvStream;
use super::SendStream;
use super::SessionId;
use super::WebTransportClose;
use super::capsule;
use super::stream;

/// Datagrams a session keeps for its reader; the oldest goes when one more arrives.
const DATAGRAM_QUEUE: usize = 64;

/// An established session, shared by its clones. Once it closes, accept and read return
/// `Ok(None)`; the handler returning closes it and its connection.
#[derive(Clone)]
pub struct WebTransportSession {
  inner: Arc<Shared>,
}

/// What a session's handles and the driver share.
pub(crate) struct Shared {
  id: SessionId,
  remote: SocketAddr,
  state: Mutex<State>,
  /// Wakes the driver for this session.
  driver: Waker,
  closed: CancellationToken,
  close: OnceLock<WebTransportClose>,
  handler_done: AtomicBool,
}

#[derive(Default)]
pub(crate) struct State {
  bidi: VecDeque<BidiStream>,
  uni: VecDeque<RecvStream>,
  datagrams: VecDeque<Bytes>,
  waiters: Vec<Waker>,
  /// Prefixed datagrams for the driver to send.
  pub(crate) outgoing: VecDeque<Bytes>,
  pub(crate) opens: VecDeque<Arc<Open>>,
  /// The close capsule for the driver to send before it finishes the CONNECT stream.
  pub(crate) capsule: Option<Bytes>,
  pub(crate) max_datagram: Option<usize>,
}

/// A stream the session asked the driver to open.
pub(crate) struct Open {
  pub(crate) bidirectional: bool,
  result: Mutex<Opened>,
}

#[derive(Default)]
struct Opened {
  stream: Option<Result<Arc<stream::Shared>, ()>>,
  waker: Option<Waker>,
}

impl Open {
  /// Hands the opened stream, or `Err` when the connection went first, to the waiting opener.
  pub(crate) fn complete(&self, stream: Result<Arc<stream::Shared>, ()>) {
    let mut result = self.result.lock().unwrap_or_else(PoisonError::into_inner);
    result.stream = Some(stream);
    if let Some(waker) = result.waker.take() {
      waker.wake();
    }
  }

  /// Whether the opener gave up waiting.
  pub(crate) fn is_abandoned(self: &Arc<Self>) -> bool {
    Arc::strong_count(self) == 1
  }
}

impl Shared {
  pub(crate) fn new(id: u64, remote: SocketAddr, driver: Waker) -> Arc<Self> {
    Arc::new(Self {
      id: SessionId(id),
      remote,
      state: Mutex::new(State::default()),
      driver,
      closed: CancellationToken::new(),
      close: OnceLock::new(),
      handler_done: AtomicBool::new(false),
    })
  }

  pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  pub(crate) fn push_bidi(&self, stream: BidiStream) {
    let mut state = self.lock();
    state.bidi.push_back(stream);
    wake_all(&mut state.waiters);
  }

  pub(crate) fn push_uni(&self, stream: RecvStream) {
    let mut state = self.lock();
    state.uni.push_back(stream);
    wake_all(&mut state.waiters);
  }

  pub(crate) fn push_datagram(&self, payload: Bytes) {
    let mut state = self.lock();
    if state.datagrams.len() == DATAGRAM_QUEUE {
      state.datagrams.pop_front();
    }
    state.datagrams.push_back(payload);
    wake_all(&mut state.waiters);
  }

  /// Ends the session with `close` unless it already ended; true the first time.
  pub(crate) fn end(&self, close: WebTransportClose) -> bool {
    let first = self.close.set(close).is_ok();
    self.closed.cancel();
    wake_all(&mut self.lock().waiters);
    first
  }

  pub(crate) fn handler_finished(&self) {
    self.handler_done.store(true, Ordering::Release);
    self.driver.wake_by_ref();
  }

  pub(crate) fn is_handler_done(&self) -> bool {
    self.handler_done.load(Ordering::Acquire)
  }

  pub(crate) fn is_ended(&self) -> bool {
    self.closed.is_cancelled()
  }

  /// Fails every pending open once the connection is gone.
  pub(crate) fn fail_opens(&self) {
    let opens = std::mem::take(&mut self.lock().opens);
    for open in opens {
      open.complete(Err(()));
    }
  }
}

fn wake_all(waiters: &mut Vec<Waker>) {
  for waker in waiters.drain(..) {
    waker.wake();
  }
}

impl WebTransportSession {
  pub(crate) fn new(inner: Arc<Shared>) -> Self {
    Self { inner }
  }

  /// The id of the session, which is the stream id of its CONNECT request.
  pub fn session_id(&self) -> SessionId {
    self.inner.id
  }

  /// The client's address.
  pub fn remote_address(&self) -> SocketAddr {
    self.inner.remote
  }

  /// Waits for the next bidirectional stream the client opens; HTTP/3 requests on the same
  /// connection reach the router meanwhile.
  pub async fn accept_bi(&self) -> Result<Option<BidiStream>, BoxError> {
    Ok(self.next(|state| state.bidi.pop_front()).await)
  }

  /// Waits for the next unidirectional stream the client opens.
  pub async fn accept_uni(&self) -> Result<Option<RecvStream>, BoxError> {
    Ok(self.next(|state| state.uni.pop_front()).await)
  }

  /// Waits for the next datagram of this session.
  pub async fn read_datagram(&self) -> Result<Option<Bytes>, BoxError> {
    Ok(self.next(|state| state.datagrams.pop_front()).await)
  }

  /// Opens a bidirectional stream to the client.
  pub async fn open_bi(&self) -> Result<BidiStream, BoxError> {
    let shared = self.open(true).await?;
    Ok(BidiStream::new(&shared))
  }

  /// Opens a unidirectional stream to the client.
  pub async fn open_uni(&self) -> Result<SendStream, BoxError> {
    let shared = self.open(false).await?;
    Ok(SendStream::new(&shared))
  }

  /// Sends an unreliable datagram; it may be dropped or arrive out of order.
  pub fn send_datagram(&self, payload: Bytes) -> Result<(), BoxError> {
    if self.inner.is_ended() {
      return Err("WebTransport session closed".into());
    }
    let mut datagram = BytesMut::with_capacity(8 + payload.len());
    // RFC 9297: the quarter stream ID of the CONNECT stream comes first.
    tako_rs_proto::h3::varint::encode(self.inner.id.0 / 4, &mut datagram);
    datagram.extend_from_slice(&payload);
    let mut state = self.inner.lock();
    match state.max_datagram {
      Some(max) if datagram.len() <= max => {}
      Some(_) => return Err("datagram too large for the connection".into()),
      None => return Err("the client does not take datagrams".into()),
    }
    let idle = state.outgoing.is_empty();
    state.outgoing.push_back(datagram.freeze());
    drop(state);
    if idle {
      self.inner.driver.wake_by_ref();
    }
    Ok(())
  }

  /// Closes the session with a code and a reason, trimmed to 1024 bytes, that the browser
  /// reports from `WebTransport.closed`.
  pub fn close(&self, code: u32, reason: &str) -> impl Future<Output = Result<(), BoxError>> {
    let (capsule, reason) = capsule::encode_close(code, reason);
    if self.inner.end(WebTransportClose { code, reason }) {
      self.inner.lock().capsule = Some(capsule);
      self.inner.driver.wake_by_ref();
    }
    std::future::ready(Ok(()))
  }

  /// Resolves once the session is closed, with the code and reason of whichever side closed it
  /// first.
  pub async fn closed(&self) -> WebTransportClose {
    self.inner.closed.cancelled().await;
    self.inner.close.get().cloned().unwrap_or_default()
  }

  /// Takes what `take` finds in the session's queues, or `None` once the session ended.
  fn next<T>(
    &self,
    mut take: impl FnMut(&mut State) -> Option<T>,
  ) -> impl Future<Output = Option<T>> {
    poll_fn(move |cx| {
      let mut state = self.inner.lock();
      if let Some(item) = take(&mut state) {
        return Poll::Ready(Some(item));
      }
      if self.inner.is_ended() {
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

  async fn open(&self, bidirectional: bool) -> Result<Arc<stream::Shared>, BoxError> {
    if self.inner.is_ended() {
      return Err("WebTransport session closed".into());
    }
    let open = Arc::new(Open {
      bidirectional,
      result: Mutex::default(),
    });
    self.inner.lock().opens.push_back(Arc::clone(&open));
    self.inner.driver.wake_by_ref();
    let opened = poll_fn(|cx| {
      let mut result = open.result.lock().unwrap_or_else(PoisonError::into_inner);
      if let Some(stream) = result.stream.take() {
        return Poll::Ready(stream);
      }
      result.waker = Some(cx.waker().clone());
      Poll::Pending
    });
    let closed = std::pin::pin!(self.inner.closed.cancelled());
    match futures_util::future::select(std::pin::pin!(opened), closed).await {
      Either::Left((Ok(stream), _)) => Ok(stream),
      _ => Err("WebTransport session closed".into()),
    }
  }
}
