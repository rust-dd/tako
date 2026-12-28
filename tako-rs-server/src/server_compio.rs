//! Compio HTTP/3 endpoint and Unix-socket helpers; the TCP listeners run `serve::on_compio`.

#[cfg(feature = "http3")]
pub(crate) mod h3;
#[cfg(unix)]
pub(crate) mod unix;
