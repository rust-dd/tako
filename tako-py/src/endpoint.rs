//! A registered Python handler, one call of it, and the answer the call owes.

use std::sync::Arc;

use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use tako_rs_core::types::Response;
use tokio::sync::oneshot;

use crate::aio::Job;
use crate::lanes::Lanes;
use crate::request::Incoming;
use crate::request::PyRequest;
use crate::response;

pub struct Endpoint {
  /// Its method and path, for the log.
  pub name: String,
  pub func: Py<PyAny>,
  pub takes_request: bool,
  pub is_async: bool,
  pub recovery: Arc<Recovery>,
}

/// What turns an exception into an answer.
pub struct Recovery {
  /// `recover(request, error)` gives what an exception handler returned, or `NotImplemented`.
  pub recover: Py<PyAny>,
  /// Whether the request is kept for it even if the handler does not take it.
  pub needs_request: bool,
}

pub struct Call {
  pub incoming: Incoming,
  pub answer: Answer,
}

pub struct Answer {
  /// Names the tasks that work on it.
  pub id: u64,
  endpoint: Arc<Endpoint>,
  request: Option<Py<PyRequest>>,
  /// Whether this is the answer to an exception, so that another one ends it.
  recovering: bool,
  reply: oneshot::Sender<Response>,
}

impl Call {
  pub fn new(
    id: u64,
    endpoint: Arc<Endpoint>,
    incoming: Incoming,
    reply: oneshot::Sender<Response>,
  ) -> Self {
    let answer = Answer {
      id,
      endpoint,
      request: None,
      recovering: false,
      reply,
    };
    Self { incoming, answer }
  }

  /// Calls the handler; an `async def` gives its coroutine.
  pub fn invoke(self, py: Python<'_>) -> (Answer, PyResult<Bound<'_, PyAny>>) {
    let Self {
      incoming,
      mut answer,
    } = self;
    let endpoint = Arc::clone(&answer.endpoint);
    let func = endpoint.func.bind(py);
    if !endpoint.takes_request && !endpoint.recovery.needs_request {
      return (answer, func.call0());
    }
    let request = match Bound::new(py, PyRequest::new(incoming)) {
      Ok(request) => request,
      Err(error) => return (answer, Err(error)),
    };
    answer.request = Some(request.clone().unbind());
    let result = if endpoint.takes_request {
      func.call1((request,))
    } else {
      func.call0()
    };
    (answer, result)
  }
}

impl Answer {
  /// Whether the client is gone, so that nobody waits for the answer.
  pub fn is_abandoned(&self) -> bool {
    self.reply.is_closed()
  }

  pub fn settle(self, py: Python<'_>, outcome: PyResult<Bound<'_, PyAny>>, lanes: &Arc<Lanes>) {
    match outcome.and_then(|value| response::convert(&value, &self.endpoint, lanes)) {
      Ok(response) => {
        let _ = self.reply.send(response);
      }
      Err(error) => self.recover(py, &error, lanes),
    }
  }

  fn recover(mut self, py: Python<'_>, error: &PyErr, lanes: &Arc<Lanes>) {
    if !self.recovering {
      self.recovering = true;
      let recover = self.endpoint.recovery.recover.bind(py);
      match recover.call1((&self.request, error.value(py))) {
        Ok(value) if value.is(py.NotImplemented()) => {}
        Ok(value) if value.hasattr(intern!(py, "__await__")).unwrap_or(false) => {
          lanes.bridge.push(Job::Recover(value.unbind(), self));
          return;
        }
        Err(raised) => {
          if raised.context(py).is_none() && !raised.value(py).is(error.value(py)) {
            raised.set_context(py, Some(error.clone_ref(py)));
          }
          return self.settle(py, Err(raised), lanes);
        }
        outcome => return self.settle(py, outcome, lanes),
      }
    }
    report(py, &self.endpoint.name, error);
    let _ = self.reply.send(response::failure());
  }
}

/// Logs `error`, which `source` raised, with its traceback.
pub fn report(py: Python<'_>, source: &str, error: &PyErr) {
  let logged = || {
    let logger = py.import("logging")?.call_method1("getLogger", ("tako",))?;
    let details = PyDict::new(py);
    details.set_item("exc_info", error.value(py))?;
    logger.call_method(intern!(py, "error"), ("%s raised", source), Some(&details))
  };
  if logged().is_err() {
    error.print(py);
  }
}
