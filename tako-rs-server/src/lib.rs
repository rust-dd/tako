#![cfg_attr(docsrs, feature(doc_cfg))]

//! The tako server: one builder for HTTP/1.1, h2c, TLS, HTTP/3, WebTransport, raw TCP, UDP and
//! QUIC, Unix sockets and the PROXY protocol, thread-per-core or multi-threaded; use it through `tako`.

pub use tako_rs_core::server_support::DrainSignal;
pub use tako_rs_core::server_support::shutdown_signal;

mod backoff;

mod config;
pub use config::H3Congestion;
pub use config::ServerConfig;
pub use config::ServerConfigError;

mod serve;

mod server;
pub use server::*;

#[cfg(feature = "tls")]
mod tls_cert;
#[cfg(feature = "tls")]
pub use tls_cert::ClientAuth;
#[cfg(feature = "tls")]
pub use tls_cert::ReloadableResolver;
#[cfg(feature = "tls")]
pub use tls_cert::TlsCert;
#[cfg(feature = "tls")]
pub use tls_cert::build_rustls_server_config;

#[cfg(feature = "http3")]
mod h3;
#[cfg(feature = "http3")]
mod quic;
#[cfg(feature = "http3")]
pub use quic::BidiStream;
#[cfg(feature = "http3")]
pub use quic::DatagramError;
#[cfg(feature = "http3")]
pub use quic::QuicError;
#[cfg(feature = "http3")]
pub use quic::RawQuicSession;
#[cfg(feature = "http3")]
pub use quic::RecvStream;
#[cfg(feature = "http3")]
pub use quic::SendStream;

#[cfg(feature = "webtransport")]
#[cfg_attr(docsrs, doc(cfg(feature = "webtransport")))]
pub mod webtransport;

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
