//! TLS HTTP server on compio; connections that pick `h2` over ALPN run on tako's HTTP/2 engine.

mod accept;
mod serve;

pub(crate) use accept::run_supervised;
pub use accept::run_with_config;
pub use serve::serve_tls_with_rustls_config;
pub use serve::serve_tls_with_rustls_config_and_shutdown;
