//! Response bodies fed by Python iterators, which wait while the client is slow.

use std::collections::VecDeque;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use bytes::Bytes;
use http_body::Body;
use http_body::Frame;
use parking_lot::Mutex;
use pyo3::exceptions::PyTypeError;
use pyo3::exceptions::asyncio::CancelledError;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use pyo3::types::PyIterator;
use pyo3::types::PyString;

use crate::aio::Job;
use crate::endpoint;
use crate::endpoint::Endpoint;
use crate::lanes::Lanes;
use crate::pool::Work;
use crate::response;

/// Queued bytes at which an iterator waits, and to which they have to fall before it goes on.
const FULL: usize = 64 * 1024;
const LOW: usize = FULL / 2;

/// What a queued chunk counts for beyond its bytes.
const OVERHEAD: usize = 128;

/// Chunks an async iterator may send in a row before the event loop gets to its other tasks.
const STREAK: u32 = 64;

/// The chunks on their way from an iterator to a [`FeedBody`].
pub struct Feed {
  state: Mutex<State>,
  lanes: Arc<Lanes>,
  /// The id of the task that runs an async iterator.
  pub task: u64,
  endpoint: Arc<Endpoint>,
}

#[derive(Default)]
struct State {
  chunks: VecDeque<Bytes>,
  size: usize,
  streak: u32,
  end: Option<Result<(), Broken>>,
  /// Whether the body was dropped.
  left: bool,
  reader: Option<Waker>,
  parked: Option<Parked>,
}

/// An iterator that waits for room.
enum Parked {
  /// The future its pump awaits.
  Async(Py<PyAny>),
  Sync(Py<PyIterator>),
}

/// What an iterator does after a chunk.
#[derive(PartialEq)]
enum Next {
  Go,
  /// Let other tasks run first.
  Yield,
  Wait,
}

impl Feed {
  /// A body that the async iterator `chunks` feeds from the event loop.
  pub fn from_async(chunks: Py<PyAny>, endpoint: &Arc<Endpoint>, lanes: &Arc<Lanes>) -> FeedBody {
    let feed = Self::new(endpoint, lanes);
    (lanes.bridge).push(Job::Stream(chunks, Arc::clone(&feed)));
    FeedBody(feed)
  }

  /// A body that `chunks` feeds from the threads for `def` handlers.
  pub fn from_sync(
    chunks: Py<PyIterator>,
    endpoint: &Arc<Endpoint>,
    lanes: &Arc<Lanes>,
  ) -> FeedBody {
    let feed = Self::new(endpoint, lanes);
    lanes.pool.submit(Work::Pull(chunks, Arc::clone(&feed)));
    FeedBody(feed)
  }

  fn new(endpoint: &Arc<Endpoint>, lanes: &Arc<Lanes>) -> Arc<Self> {
    Arc::new(Self {
      state: Mutex::default(),
      task: lanes.bridge.next_id(),
      lanes: Arc::clone(lanes),
      endpoint: Arc::clone(endpoint),
    })
  }

  fn push(&self, chunk: Bytes) -> Next {
    let mut state = self.state.lock();
    // An empty chunk would end an HTTP/1.1 body.
    if !chunk.is_empty() && !state.left {
      state.size += chunk.len() + OVERHEAD;
      state.chunks.push_back(chunk);
      wake(&mut state);
    }
    state.streak += 1;
    if state.size >= FULL {
      state.streak = 0;
      Next::Wait
    } else if state.streak >= STREAK {
      state.streak = 0;
      Next::Yield
    } else {
      Next::Go
    }
  }

  /// Keeps `parked` until there is room again; gives it back if there is by now.
  fn park(&self, parked: Parked) -> Option<Parked> {
    let mut state = self.state.lock();
    if state.left || state.size <= LOW {
      return Some(parked);
    }
    state.parked = Some(parked);
    None
  }

  fn end(&self, end: Result<(), Broken>) {
    let mut state = self.state.lock();
    state.end = Some(end);
    wake(&mut state);
  }

  fn fail(&self, py: Python<'_>, error: &PyErr) {
    self.report(py, error);
    self.end(Err(Broken));
  }

  fn report(&self, py: Python<'_>, error: &PyErr) {
    let source = format!("the stream of {}", self.endpoint.name);
    endpoint::report(py, &source, error);
  }
}

fn wake(state: &mut State) {
  if let Some(reader) = state.reader.take() {
    reader.wake();
  }
}

/// The body the connection reads.
pub struct FeedBody(Arc<Feed>);

impl Body for FeedBody {
  type Data = Bytes;
  type Error = Broken;

  fn poll_frame(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Option<Result<Frame<Bytes>, Broken>>> {
    let feed = &self.0;
    let mut state = feed.state.lock();
    let Some(chunk) = state.chunks.pop_front() else {
      if let Some(end) = &state.end {
        return Poll::Ready(end.err().map(Err));
      }
      state.reader = Some(cx.waker().clone());
      return Poll::Pending;
    };
    state.size -= chunk.len() + OVERHEAD;
    let parked = if state.size <= LOW {
      state.parked.take()
    } else {
      None
    };
    drop(state);
    match parked {
      Some(Parked::Async(future)) => (feed.lanes.bridge).push(Job::Resolve(future, Ok(None))),
      Some(Parked::Sync(chunks)) => {
        (feed.lanes.pool).submit(Work::Pull(chunks, Arc::clone(feed)));
      }
      None => {}
    }
    Poll::Ready(Some(Ok(Frame::data(chunk))))
  }
}

impl Drop for FeedBody {
  fn drop(&mut self) {
    let feed = &self.0;
    let mut state = feed.state.lock();
    state.left = true;
    state.chunks.clear();
    let (ended, parked) = (state.end.is_some(), state.parked.take());
    drop(state);
    if let Some(Parked::Sync(chunks)) = parked {
      (feed.lanes.pool).submit(Work::Close(chunks, Arc::clone(feed)));
    } else if !ended {
      feed.lanes.bridge.push(Job::Cancel(feed.task));
    }
  }
}

/// The iterator of a body raised, so the response cannot be completed.
#[derive(Clone, Copy, Debug)]
pub struct Broken;

impl fmt::Display for Broken {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("the iterator of a response body raised")
  }
}

impl std::error::Error for Broken {}

/// Sends chunks until the client is behind, which parks the iterator without a thread.
pub fn pull(mut chunks: Bound<'_, PyIterator>, feed: &Arc<Feed>) {
  let py = chunks.py();
  loop {
    if feed.state.lock().left {
      return close(&chunks, feed);
    }
    let chunk = match chunks.next().map(|item| item.and_then(|item| bytes(&item))) {
      None => {
        feed.end(Ok(()));
        return close(&chunks, feed);
      }
      Some(Ok(chunk)) => chunk,
      Some(Err(error)) => {
        feed.fail(py, &error);
        return close(&chunks, feed);
      }
    };
    if feed.push(chunk) == Next::Wait {
      match feed.park(Parked::Sync(chunks.unbind())) {
        Some(Parked::Sync(back)) => chunks = back.into_bound(py),
        _ => return,
      }
    }
  }
}

/// Closes a generator or a file; other iterators have no `close`.
pub fn close(chunks: &Bound<'_, PyIterator>, feed: &Feed) {
  let py = chunks.py();
  if let Ok(Some(close)) = chunks.getattr_opt(intern!(py, "close"))
    && let Err(error) = close.call0()
  {
    feed.report(py, &error);
  }
}

fn bytes(chunk: &Bound<'_, PyAny>) -> PyResult<Bytes> {
  if let Ok(data) = chunk.cast::<PyBytes>() {
    return Ok(response::shared(data));
  }
  if let Ok(text) = chunk.cast::<PyString>() {
    return Ok(Bytes::copy_from_slice(text.to_str()?.as_bytes()));
  }
  let kind = chunk.get_type().name()?;
  Err(PyTypeError::new_err(format!(
    "a streamed body yields bytes or str, not {kind}"
  )))
}

/// Where the pump of an async iterator puts its chunks.
#[pyclass(frozen, module = "tako._native")]
pub struct Sink {
  feed: Arc<Feed>,
  event_loop: Py<PyAny>,
}

impl Sink {
  pub fn new(feed: Arc<Feed>, event_loop: Py<PyAny>) -> Self {
    Self { feed, event_loop }
  }
}

#[pymethods]
impl Sink {
  /// Queues a chunk; gives a future to await before the next one, or `None`.
  fn send<'py>(&self, chunk: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyAny>>> {
    let py = chunk.py();
    let next = self.feed.push(bytes(chunk)?);
    if next == Next::Go {
      return Ok(None);
    }
    let future = self
      .event_loop
      .bind(py)
      .call_method0(intern!(py, "create_future"))?;
    let waiting = Parked::Async(future.clone().unbind());
    let ready = if next == Next::Wait {
      self.feed.park(waiting)
    } else {
      Some(waiting)
    };
    if let Some(Parked::Async(waiting)) = ready {
      let done = Job::Resolve(waiting, Ok(None));
      self.feed.lanes.bridge.push(done);
    }
    Ok(Some(future))
  }

  fn finish(&self) {
    self.feed.end(Ok(()));
  }

  /// Logs the exception and breaks the response off, unless it is only that the client left.
  fn fail(&self, error: Bound<'_, PyAny>) {
    let py = error.py();
    if error.is_instance_of::<CancelledError>() && self.feed.state.lock().left {
      return;
    }
    self.feed.fail(py, &PyErr::from_value(error));
  }
}
