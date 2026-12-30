//! Threads for `def` handlers. One thread drains the queue while handlers are short; more join
//! only when it is stuck in a slow one, so that short handlers do not fight over the GIL.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::thread::Thread;
use std::time::Duration;

use crossbeam_queue::SegQueue;
use parking_lot::Condvar;
use parking_lot::Mutex;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::PyIterator;

use crate::aio::Job;
use crate::endpoint::Call;
use crate::lanes::Lanes;
use crate::stream;
use crate::stream::Feed;

/// How long queued work waits behind a busy thread before another one starts.
const STALL: Duration = Duration::from_millis(1);

/// Quiet ticks after which the watcher sleeps until the next work.
const QUIET_TICKS: u32 = 50;

#[allow(clippy::large_enum_variant, reason = "nearly all are calls")]
pub enum Work {
  Call(Call),
  /// `function()`, for a future of the event loop.
  Run(Py<PyAny>, Py<PyAny>),
  /// An iterator whose chunks go to a response body.
  Pull(Py<PyIterator>, Arc<Feed>),
  /// An iterator whose client left.
  Close(Py<PyIterator>, Arc<Feed>),
}

pub struct Pool {
  queue: SegQueue<Work>,
  /// Threads that drain the queue, including those a permit is on its way to.
  active: AtomicUsize,
  finished: AtomicU64,
  permits: Mutex<usize>,
  wake: Condvar,
  watcher_sleeps: AtomicBool,
  watcher: Mutex<Option<Thread>>,
  size: usize,
  stopped: AtomicBool,
  threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Pool {
  pub fn new(size: usize) -> Self {
    Self {
      queue: SegQueue::new(),
      active: AtomicUsize::new(0),
      finished: AtomicU64::new(0),
      permits: Mutex::new(0),
      wake: Condvar::new(),
      watcher_sleeps: AtomicBool::new(false),
      watcher: Mutex::new(None),
      size: size.max(1),
      stopped: AtomicBool::new(false),
      threads: Mutex::new(Vec::new()),
    }
  }

  /// Starts the threads of the pool in `lanes`.
  pub fn spawn(&self, lanes: &Arc<Lanes>) -> std::io::Result<()> {
    let start = |name: String, run: fn(&Arc<Lanes>)| {
      let lanes = Arc::clone(lanes);
      let thread = std::thread::Builder::new().name(name);
      let handle = thread.spawn(move || run(&lanes))?;
      let thread = handle.thread().clone();
      self.threads.lock().push(handle);
      std::io::Result::Ok(thread)
    };
    for index in 0..self.size {
      start(format!("tako-py-{index}"), |lanes| lanes.pool.work(lanes))?;
    }
    let watcher = start("tako-py-watch".to_owned(), |lanes| lanes.pool.watch())?;
    *self.watcher.lock() = Some(watcher);
    Ok(())
  }

  pub fn submit(&self, work: Work) {
    self.queue.push(work);
    if self.active.load(Ordering::SeqCst) == 0 {
      self.activate(0);
    }
    if self.watcher_sleeps.load(Ordering::SeqCst)
      && self.watcher_sleeps.swap(false, Ordering::SeqCst)
      && let Some(watcher) = &*self.watcher.lock()
    {
      watcher.unpark();
    }
  }

  /// Wakes one more thread, if `active` threads are running.
  fn activate(&self, active: usize) {
    let grown =
      self
        .active
        .compare_exchange(active, active + 1, Ordering::SeqCst, Ordering::SeqCst);
    if grown.is_ok() {
      *self.permits.lock() += 1;
      self.wake.notify_one();
    }
  }

  fn work(&self, lanes: &Arc<Lanes>) {
    // Attached for its whole life: entering Python anew for every burst builds a thread state.
    Python::attach(|py| {
      while py.detach(|| self.wait()) {
        loop {
          while let Some(work) = self.queue.pop() {
            perform(py, work, lanes);
            self.finished.fetch_add(1, Ordering::Relaxed);
          }
          self.active.fetch_sub(1, Ordering::SeqCst);
          if self.queue.is_empty() || !self.resume() {
            break;
          }
        }
      }
    });
  }

  /// Takes the role of the only active thread back, for work that came as it was given up.
  fn resume(&self) -> bool {
    let taken = self
      .active
      .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst);
    taken.is_ok()
  }

  fn wait(&self) -> bool {
    let mut permits = self.permits.lock();
    while *permits == 0 {
      if self.stopped.load(Ordering::Relaxed) {
        return false;
      }
      self.wake.wait(&mut permits);
    }
    *permits -= 1;
    true
  }

  fn watch(&self) {
    let (mut seen, mut quiet) = (0, 0);
    while !self.stopped.load(Ordering::Relaxed) {
      std::thread::sleep(STALL);
      let finished = self.finished.load(Ordering::Relaxed);
      let active = self.active.load(Ordering::SeqCst);
      if active > 0 && active < self.size && finished == seen && !self.queue.is_empty() {
        self.activate(active);
      }
      quiet = if finished == seen && active == 0 {
        quiet + 1
      } else {
        0
      };
      seen = finished;
      if quiet > QUIET_TICKS {
        self.watcher_sleeps.store(true, Ordering::SeqCst);
        if self.queue.is_empty() && !self.stopped.load(Ordering::SeqCst) {
          std::thread::park();
        }
        self.watcher_sleeps.store(false, Ordering::SeqCst);
        quiet = 0;
      }
    }
  }

  /// Ends every thread that has nothing to do, and the others after their work.
  pub fn stop(&self) {
    {
      let _permits = self.permits.lock();
      self.stopped.store(true, Ordering::SeqCst);
      self.wake.notify_all();
    }
    if let Some(watcher) = &*self.watcher.lock() {
      watcher.unpark();
    }
  }

  /// Blocks until the threads ended after [`Self::stop`]; the caller must not hold the GIL.
  pub fn join(&self) {
    let threads = std::mem::take(&mut *self.threads.lock());
    for thread in threads {
      let _ = thread.join();
    }
  }
}

fn perform(py: Python<'_>, work: Work, lanes: &Arc<Lanes>) {
  match work {
    Work::Call(call) if call.answer.is_abandoned() => {}
    Work::Call(call) => {
      let (answer, outcome) = call.invoke(py);
      answer.settle(py, outcome, lanes);
    }
    Work::Run(function, future) => {
      let waits = || {
        let done = future.call_method0(py, intern!(py, "done"))?;
        PyResult::Ok(!done.is_truthy(py)?)
      };
      if waits().unwrap_or(false) {
        let outcome = function.call0(py).map(Some);
        lanes.bridge.push(Job::Resolve(future, outcome));
      }
    }
    Work::Pull(chunks, feed) => stream::pull(chunks.into_bound(py), &feed),
    Work::Close(chunks, feed) => stream::close(chunks.bind(py), &feed),
  }
}
