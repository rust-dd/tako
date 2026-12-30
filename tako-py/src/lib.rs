//! Python bindings for the tako web framework.

mod aio;
mod cookies;
mod endpoint;
mod headers;
mod json;
mod lanes;
mod pool;
mod request;
mod response;
mod routes;
mod server;
mod stream;

use pyo3::prelude::*;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[pymodule]
mod _native {
  #[pymodule_export]
  use super::headers::Headers;
  #[pymodule_export]
  use super::request::PyRequest;
  #[pymodule_export]
  use super::response::PyResponse;
  #[pymodule_export]
  use super::response::respond;
  #[pymodule_export]
  use super::routes::RouteTable;
  #[pymodule_export]
  use super::server::Server;
  #[pymodule_export]
  use super::server::check_tls;
  #[pymodule_export]
  use super::stream::Sink;
}
