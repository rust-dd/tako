use tako_rs_server::Backend;
use tako_rs_server::Server;
use tako_rs_server::ServerBuilder;

/// A server on the calling Tokio runtime; compio has no such mode, so one compio worker thread.
#[cfg(not(feature = "compio"))]
pub fn builder() -> ServerBuilder<tako_rs_server::CurrentRuntime<tako_rs_server::Tokio>> {
  Server::builder()
    .multi_threaded(Backend::Tokio)
    .on_current_runtime()
}

/// A server on the calling Tokio runtime; compio has no such mode, so one compio worker thread.
#[cfg(feature = "compio")]
pub fn builder() -> ServerBuilder<tako_rs_server::ThreadPerCore<tako_rs_server::Compio>> {
  Server::builder()
    .thread_per_core(Backend::Compio)
    .workers(1)
}
