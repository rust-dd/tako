use std::any::Any;
use std::fmt;
use std::io;
use std::sync::Arc;

/// Why a worker stopped serving.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum WorkerErrorKind {
  /// Its runtime or a listener on it could not start.
  Startup,
  /// A listener failed while serving.
  Io,
  Panic,
  /// It returned without a shutdown request.
  UnexpectedExit,
}

/// A worker failure; [`ServerHandle::result`](crate::ServerHandle::result) returns it inside a
/// [`ServerError`](crate::ServerError).
#[derive(Clone, Debug)]
pub struct WorkerError {
  worker: usize,
  kind: WorkerErrorKind,
  source: Arc<io::Error>,
}

impl WorkerError {
  /// The zero-based worker index; the multi-threaded server is worker 0.
  pub fn worker(&self) -> usize {
    self.worker
  }

  pub fn kind(&self) -> WorkerErrorKind {
    self.kind
  }

  pub(crate) fn new(worker: usize, kind: WorkerErrorKind, error: io::Error) -> Self {
    Self {
      worker,
      kind,
      source: Arc::new(error),
    }
  }

  pub(crate) fn panic(worker: usize, payload: &(dyn Any + Send)) -> Self {
    let message = payload
      .downcast_ref::<String>()
      .map(String::as_str)
      .or_else(|| payload.downcast_ref::<&str>().copied())
      .unwrap_or("non-string panic payload");
    Self::new(
      worker,
      WorkerErrorKind::Panic,
      io::Error::other(message.to_owned()),
    )
  }
}

impl fmt::Display for WorkerError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(
      formatter,
      "worker {} ({:?}): {}",
      self.worker, self.kind, self.source
    )
  }
}

impl std::error::Error for WorkerError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    Some(self.source.as_ref())
  }
}
