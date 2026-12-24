//! HTTP/3 code shared by the quinn and `compio-quic` servers: the request bridge and the
//! WebTransport hand-off.

pub(crate) mod connection;
pub(crate) mod request;
pub(crate) mod sessions;
