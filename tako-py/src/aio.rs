//! Runs coroutines on the asyncio loop, fed by a queue that needs no GIL to push to.

use std::collections::HashMap;
use std::io::Read;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crossbeam_queue::SegQueue;
use parking_lot::Mutex;
use pyo3::exceptions::PyRuntimeError;
use pyo3::exceptions::PyStopIteration;
use pyo3::exceptions::asyncio::CancelledError;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::endpoint::Answer;
use crate::endpoint::Call;
use crate::lanes::Lanes;
use crate::stream::Feed;
use crate::stream::Sink;

/// Jobs one wake-up runs before the loop gets to its other callbacks.
const BATCH: usize = 256;

#[allow(clippy::large_enum_variant, reason = "nearly all are calls")]
pub enum Job {
  Call(Call),
  /// A coroutine that gives the answer to a call that failed.
  Recover(Py<PyAny>, Answer),
  /// An async iterator whose chunks go to a response body.
  Stream(Py<PyAny>, Arc<Feed>),
  /// An asyncio future and its outcome, `None` for one that only waits.
  Resolve(Py<PyAny>, PyResult<Option<Py<PyAny>>>),
  Cancel(u64),
}

/// The side other threads push to.
pub struct Bridge {
  queue: SegQueue<Job>,
  /// Whether a wake-up is already on its way to the loop.
  armed: AtomicBool,
  wake: UnixStream,
  next: AtomicU64,
}

impl Bridge {
  pub fn new(wake: UnixStream) -> Self {
    Self {
      queue: SegQueue::new(),
      armed: AtomicBool::new(false),
      wake,
      next: AtomicU64::new(0),
    }
  }

  /// Names a task, so that [`Job::Cancel`] can find it.
  pub fn next_id(&self) -> u64 {
    self.next.fetch_add(1, Ordering::Relaxed)
  }

  pub fn push(&self, job: Job) {
    self.queue.push(job);
    self.arm();
  }

  fn arm(&self) {
    if !self.armed.swap(true, Ordering::SeqCst) {
      let _ = (&self.wake).write(&[1]);
    }
  }
}

/// Cancels a request's task, unless disarmed.
pub struct CancelOnDrop(Option<(Arc<Lanes>, u64)>);

impl CancelOnDrop {
  pub fn new(lanes: &Arc<Lanes>, id: u64) -> Self {
    Self(Some((Arc::clone(lanes), id)))
  }

  pub fn disarm(mut self) {
    self.0 = None;
  }
}

impl Drop for CancelOnDrop {
  fn drop(&mut self) {
    if let Some((lanes, id)) = self.0.take() {
      lanes.bridge.push(Job::Cancel(id));
    }
  }
}

type Tasks = Arc<Mutex<HashMap<u64, Py<PyAny>>>>;

/// The side the event loop drains.
pub struct Drain {
  lanes: Arc<Lanes>,
  wake: UnixStream,
  event_loop: Py<PyAny>,
  task: Py<PyAny>,
  options: Py<PyDict>,
  /// `pump(chunks, sink)`, which runs an async iterator.
  pump: Py<PyAny>,
  /// Tasks that did not finish on their first step.
  suspended: Tasks,
}

impl Drain {
  pub fn start(
    event_loop: &Bound<'_, PyAny>,
    pump: Py<PyAny>,
    threads: usize,
  ) -> PyResult<(Self, Arc<Lanes>)> {
    let py = event_loop.py();
    let (receiver, sender) = UnixStream::pair()?;
    receiver.set_nonblocking(true)?;
    sender.set_nonblocking(true)?;
    let options = PyDict::new(py);
    options.set_item("loop", event_loop)?;
    options.set_item("eager_start", true)?;
    let task = py.import("asyncio")?.getattr("Task")?.unbind();
    let lanes = Lanes::start(sender, threads)?;
    let drain = Self {
      lanes: Arc::clone(&lanes),
      wake: receiver,
      event_loop: event_loop.clone().unbind(),
      task,
      options: options.unbind(),
      pump,
      suspended: Tasks::default(),
    };
    Ok((drain, lanes))
  }

  pub fn fileno(&self) -> i32 {
    self.wake.as_raw_fd()
  }

  /// The tasks that have not finished.
  pub fn tasks(&self, py: Python<'_>) -> Vec<Py<PyAny>> {
    let suspended = self.suspended.lock();
    suspended.values().map(|task| task.clone_ref(py)).collect()
  }

  pub fn run(&self, py: Python<'_>) -> PyResult<()> {
    let bridge = &self.lanes.bridge;
    let mut wakes = [0; 16];
    let _ = (&self.wake).read(&mut wakes);
    bridge.armed.store(false, Ordering::SeqCst);
    for _ in 0..BATCH {
      let Some(job) = bridge.queue.pop() else {
        return Ok(());
      };
      if let Err(error) = self.perform(py, job) {
        bridge.arm();
        return Err(error);
      }
    }
    bridge.arm();
    Ok(())
  }

  fn perform(&self, py: Python<'_>, job: Job) -> PyResult<()> {
    match job {
      Job::Call(call) if call.answer.is_abandoned() => Ok(()),
      Job::Call(call) => {
        let (answer, coroutine) = call.invoke(py);
        match coroutine {
          Ok(coroutine) => self.run_task(answer.id, &coroutine, Some(answer)),
          Err(error) => {
            answer.settle(py, Err(error), &self.lanes);
            Ok(())
          }
        }
      }
      Job::Recover(coroutine, answer) => self.run_task(answer.id, coroutine.bind(py), Some(answer)),
      Job::Stream(chunks, feed) => {
        let id = feed.task;
        let sink = Sink::new(feed, self.event_loop.clone_ref(py));
        let coroutine = self.pump.bind(py).call1((chunks, sink))?;
        self.run_task(id, &coroutine, None)
      }
      Job::Resolve(future, outcome) => resolve(future.bind(py), outcome),
      Job::Cancel(id) => {
        let task = (self.suspended.lock().get(&id)).map(|task| task.clone_ref(py));
        task.map_or(Ok(()), |task| {
          task.call_method0(py, intern!(py, "cancel")).map(drop)
        })
      }
    }
  }

  fn run_task(
    &self,
    id: u64,
    coroutine: &Bound<'_, PyAny>,
    answer: Option<Answer>,
  ) -> PyResult<()> {
    let py = coroutine.py();
    let options = Some(self.options.bind(py));
    let task = self.task.bind(py).call((coroutine,), options)?;
    if task.call_method0(intern!(py, "done"))?.is_truthy()? {
      return finish(&task, answer, &self.lanes);
    }
    self.suspended.lock().insert(id, task.clone().unbind());
    let finish = Finish {
      id,
      answer: Mutex::new(answer),
      suspended: Arc::clone(&self.suspended),
      lanes: Arc::clone(&self.lanes),
    };
    task.call_method1(intern!(py, "add_done_callback"), (finish,))?;
    Ok(())
  }
}

/// Passes on what a task that is done gave or raised.
fn finish(task: &Bound<'_, PyAny>, answer: Option<Answer>, lanes: &Arc<Lanes>) -> PyResult<()> {
  let py = task.py();
  let outcome = task.call_method0(intern!(py, "result"));
  let cancelled = matches!(&outcome, Err(error) if error.is_instance_of::<CancelledError>(py));
  if cancelled && answer.as_ref().is_none_or(Answer::is_abandoned) {
    return Ok(());
  }
  match answer {
    Some(answer) => {
      answer.settle(py, outcome, lanes);
      Ok(())
    }
    None => outcome.map(drop),
  }
}

fn resolve(future: &Bound<'_, PyAny>, outcome: PyResult<Option<Py<PyAny>>>) -> PyResult<()> {
  let py = future.py();
  if future.call_method0(intern!(py, "done"))?.is_truthy()? {
    return Ok(());
  }
  let set = match outcome {
    Ok(value) => future.call_method1(intern!(py, "set_result"), (value,)),
    Err(error) => {
      // A future refuses this one, as it would end the coroutine that awaits it.
      let error = if error.is_instance_of::<PyStopIteration>(py) {
        let raised = PyRuntimeError::new_err("a handler raised StopIteration");
        raised.set_cause(py, Some(error));
        raised
      } else {
        error
      };
      future.call_method1(intern!(py, "set_exception"), (error.into_value(py),))
    }
  };
  set.map(drop)
}

/// The done callback of a suspended task.
#[pyclass(frozen)]
struct Finish {
  id: u64,
  answer: Mutex<Option<Answer>>,
  suspended: Tasks,
  lanes: Arc<Lanes>,
}

#[pymethods]
impl Finish {
  fn __call__(&self, task: &Bound<'_, PyAny>) -> PyResult<()> {
    let kept = self.suspended.lock().remove(&self.id);
    drop(kept);
    let answer = self.answer.lock().take();
    finish(task, answer, &self.lanes)
  }
}
