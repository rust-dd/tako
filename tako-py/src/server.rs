//! Starts a tako server whose routes are Python handlers.

use std::io;
use std::net::TcpListener;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Duration;

use http::Method;
use http::header::ALLOW;
use pyo3::IntoPyObjectExt;
use pyo3::exceptions::PyOSError;
use pyo3::exceptions::PyRuntimeError;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use tako_rs_core::extractors::FromRequest;
use tako_rs_core::middleware::Next;
use tako_rs_core::router::Router;
use tako_rs_core::router_state::MatchedPath;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;
use tako_rs_server::H3;
use tako_rs_server::Http;
use tako_rs_server::ServerConfig;
use tako_rs_server::ServerError;
use tako_rs_server::ServerHandle;
use tako_rs_server::Tls;
use tako_rs_server::TlsCert;
use tako_rs_server::Tokio;
use tokio::sync::Notify;
use tokio::sync::oneshot;

use crate::aio::CancelOnDrop;
use crate::aio::Drain;
use crate::aio::Job;
use crate::endpoint::Call;
use crate::endpoint::Endpoint;
use crate::endpoint::Recovery;
use crate::lanes::Lanes;
use crate::pool::Work;
use crate::request::Incoming;
use crate::response;

/// What `tako._pipeline` made of an app.
#[derive(FromPyObject)]
struct App {
  /// `(method, path, handler, takes_request, is_async)`
  routes: Vec<(String, String, Py<PyAny>, bool, bool)>,
  /// Answers requests without a route, if there is middleware to see them.
  unrouted: Option<Py<PyAny>>,
  recover: Py<PyAny>,
  recovery_needs_request: bool,
  pump: Py<PyAny>,
}

/// The keyword arguments of `App.run`.
#[derive(FromPyObject)]
struct Options {
  io_threads: usize,
  threads: usize,
  max_body: Option<usize>,
  drain_timeout: f64,
  tls: Option<(String, String)>,
  http3: bool,
}

#[pyclass(frozen, module = "tako._native")]
pub struct Server {
  stop: Arc<Notify>,
  drain: Drain,
  lanes: Arc<Lanes>,
}

#[pymethods]
impl Server {
  /// Serves on the listening socket `fd`, which it takes over. At the end `stopped` tells whether
  /// open requests were dropped, or raises why the server failed.
  #[new]
  fn new(
    py: Python<'_>,
    app: App,
    options: Options,
    event_loop: &Bound<'_, PyAny>,
    fd: i32,
    stopped: Py<PyAny>,
  ) -> PyResult<Self> {
    // SAFETY: the caller detached `fd` from its socket object, so nothing else owns it.
    let listener = TcpListener::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let config = config(&options)?;
    let pump = app.pump.clone_ref(py);
    let (drain, lanes) = Drain::start(event_loop, pump, options.threads)?;
    let stop = Arc::new(Notify::new());
    let started = router(app, options.max_body, &lanes).and_then(|router| {
      let started = py.detach(|| start(router, config, &options, listener));
      let handle = started.map_err(failed)?;
      supervise(handle, Arc::clone(&stop), Arc::clone(&lanes), stopped)
    });
    if let Err(error) = started {
      lanes.pool.stop();
      return Err(error);
    }
    Ok(Self { stop, drain, lanes })
  }

  /// What the event loop watches for work.
  fn fileno(&self) -> i32 {
    self.drain.fileno()
  }

  fn drain(&self, py: Python<'_>) -> PyResult<()> {
    self.drain.run(py)
  }

  /// The tasks of requests and streams that have not finished.
  fn tasks(&self, py: Python<'_>) -> Vec<Py<PyAny>> {
    self.drain.tasks(py)
  }

  /// Runs `function()` on a thread for `def` handlers and gives its outcome to `future`.
  fn submit(&self, function: Py<PyAny>, future: Py<PyAny>) {
    self.lanes.pool.submit(Work::Run(function, future));
  }

  /// Stops accepting connections, and closes the open ones once their requests are answered.
  fn trigger(&self) {
    self.stop.notify_one();
  }

  /// Ends the threads for `def` handlers and resolves `future` once they are gone.
  fn close(&self, future: Py<PyAny>) -> PyResult<()> {
    let lanes = Arc::clone(&self.lanes);
    on_thread(move || {
      lanes.pool.stop();
      lanes.pool.join();
      lanes.bridge.push(Job::Resolve(future, Ok(None)));
    })
  }
}

/// Waits on a thread for `stop` or a failure, drains the server and resolves `stopped`.
fn supervise(
  handle: ServerHandle,
  stop: Arc<Notify>,
  lanes: Arc<Lanes>,
  stopped: Py<PyAny>,
) -> PyResult<()> {
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_time()
    .build()?;
  on_thread(move || {
    let outcome = runtime.block_on(async {
      tokio::select! {
        () = handle.join() => {}
        () = stop.notified() => {}
      }
      // The configured `drain_timeout` is the shorter one.
      handle.shutdown(Duration::MAX).await
    });
    let dropped = match outcome {
      Ok(()) => Ok(false),
      Err(error) if is_late(&error) => Ok(true),
      Err(error) => Err(failed(error)),
    };
    let dropped = dropped
      .and_then(|dropped| Python::attach(|py| dropped.into_py_any(py)))
      .map(Some);
    lanes.bridge.push(Job::Resolve(stopped, dropped));
  })
}

fn is_late(error: &ServerError) -> bool {
  let error = error.downcast_ref::<io::Error>();
  error.is_some_and(|error| error.kind() == io::ErrorKind::TimedOut)
}

fn on_thread(wait: impl FnOnce() + Send + 'static) -> PyResult<()> {
  let thread = std::thread::Builder::new().name("tako-py-stop".to_owned());
  thread.spawn(wait)?;
  Ok(())
}

/// Raises `ValueError` if a server could not use the certificate.
#[pyfunction]
pub fn check_tls(cert: &str, key: &str) -> PyResult<()> {
  let pair = TlsCert::pem_paths(cert, key);
  match tako_rs_server::build_rustls_server_config(&pair, Vec::new()) {
    Ok(_) => Ok(()),
    Err(error) => Err(PyValueError::new_err(format!(
      "cannot serve TLS with the certificate {cert} and the key {key}: {error:#}"
    ))),
  }
}

fn failed(error: ServerError) -> PyErr {
  let message = error.to_string();
  if error.downcast_ref::<io::Error>().is_some() {
    PyOSError::new_err(message)
  } else {
    PyRuntimeError::new_err(message)
  }
}

fn config(options: &Options) -> PyResult<ServerConfig> {
  let drain_timeout = Duration::try_from_secs_f64(options.drain_timeout)
    .map_err(|error| PyValueError::new_err(format!("drain_timeout: {error}")))?;
  Ok(ServerConfig::default().drain_timeout(drain_timeout))
}

fn start(
  router: Router,
  config: ServerConfig,
  options: &Options,
  listener: TcpListener,
) -> Result<ServerHandle, ServerError> {
  let address = listener.local_addr()?;
  let server = tako_rs_server::Server::builder().thread_per_core(Tokio);
  let server = server.workers(options.io_threads).config(config);
  let server = match &options.tls {
    None => server.listen(Http, listener),
    Some((cert, key)) => {
      let cert = TlsCert::pem_paths(cert, key);
      let server = server.listen(Tls(cert.clone()), listener);
      if options.http3 {
        server.listen(H3(cert), address)
      } else {
        server
      }
    }
  };
  server.start(router)
}

fn router(app: App, max_body: Option<usize>, lanes: &Arc<Lanes>) -> PyResult<Router> {
  let mut router = Router::new();
  match max_body {
    Some(bytes) => router.body_limit(bytes),
    None => router.disable_body_limit(),
  };
  router.fallback(async |_: Request| response::not_found());
  let recovery = Arc::new(Recovery {
    recover: app.recover,
    needs_request: app.recovery_needs_request,
  });
  for (method, path, func, takes_request, is_async) in app.routes {
    let name = format!("{method} {path}");
    let method = Method::from_bytes(method.as_bytes())
      .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let endpoint = Arc::new(Endpoint {
      name,
      func,
      takes_request,
      is_async,
      recovery: Arc::clone(&recovery),
    });
    let lanes = Arc::clone(lanes);
    router.route(method, &path, async move |incoming: Incoming| {
      answer(incoming, &endpoint, &lanes).await
    });
  }
  if let Some(func) = app.unrouted {
    let endpoint = Arc::new(Endpoint {
      name: "a request without a route".to_owned(),
      func,
      takes_request: true,
      is_async: true,
      recovery,
    });
    let lanes = Arc::clone(lanes);
    router.middleware(async move |req: Request, next: Next| {
      if req.extensions().get::<MatchedPath>().is_some() {
        return next.run(req).await;
      }
      answer_unrouted(req, next, &endpoint, &lanes).await
    });
  }
  Ok(router)
}

async fn answer(incoming: Incoming, endpoint: &Arc<Endpoint>, lanes: &Arc<Lanes>) -> Response {
  let (reply, answered) = oneshot::channel();
  let id = lanes.bridge.next_id();
  let call = Call::new(id, Arc::clone(endpoint), incoming, reply);
  let cancel = CancelOnDrop::new(lanes, id);
  if endpoint.is_async {
    lanes.bridge.push(Job::Call(call));
  } else {
    lanes.pool.submit(Work::Call(call));
  }
  let response = answered.await;
  cancel.disarm();
  response.unwrap_or_else(|_| response::failure())
}

/// Passes a request on to the Python middleware with what the router says of its path.
async fn answer_unrouted(
  mut req: Request,
  next: Next,
  endpoint: &Arc<Endpoint>,
  lanes: &Arc<Lanes>,
) -> Response {
  let mut probe = Request::default();
  *probe.method_mut() = req.method().clone();
  *probe.uri_mut() = req.uri().clone();
  let mut missed = next.run(probe).await;
  match Incoming::from_request(&mut req).await {
    Ok(mut incoming) => {
      incoming.allow = missed.headers_mut().remove(ALLOW);
      answer(incoming, endpoint, lanes).await
    }
    Err(refused) => refused,
  }
}
