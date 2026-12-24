#![cfg_attr(docsrs, feature(doc_cfg))]

//! The tako server: one builder for HTTP/1.1, h2c, TLS, HTTP/3, raw TCP, UDP and QUIC, Unix
//! sockets and the PROXY protocol, thread-per-core or multi-threaded; use it through `tako`.

pub use tako_rs_core::server_support::shutdown_signal;

mod config;
pub use config::AcceptBackoff;
pub use config::H3Congestion;
pub use config::ServerConfig;
pub use config::ServerConfigError;

mod serve;

mod server;
pub use server::*;

mod tls_cert;
#[cfg(feature = "tls")]
pub use tls_cert::ClientAuth;
#[cfg(feature = "tls")]
pub use tls_cert::ReloadableResolver;
pub use tls_cert::TlsCert;
#[cfg(feature = "tls")]
pub use tls_cert::build_rustls_server_config;

#[cfg(all(feature = "compio", feature = "webtransport"))]
mod server_compio;

#[cfg(all(feature = "http3", not(feature = "webtransport")))]
mod h3;
#[cfg(feature = "webtransport")]
mod h3_common;
#[cfg(feature = "http3")]
mod quic;

#[cfg(feature = "webtransport")]
#[cfg_attr(docsrs, doc(cfg(feature = "webtransport")))]
pub mod webtransport;

#[cfg(all(feature = "webtransport", not(feature = "compio")))]
mod server_h3;

#[cfg(feature = "http3")]
mod server_quic;
#[cfg(feature = "http3")]
pub use server_quic::RawQuicSession;

#[cfg(feature = "udp")]
mod server_udp;

#[cfg(feature = "proxy-protocol")]
#[cfg_attr(docsrs, doc(cfg(feature = "proxy-protocol")))]
pub mod proxy_protocol;

#[cfg(feature = "socket-activation")]
#[cfg_attr(docsrs, doc(cfg(feature = "socket-activation")))]
pub mod socket_activation;

mod bind;
pub use bind::bind_with_port_fallback;

#[cfg(unix)]
mod unix_path;
