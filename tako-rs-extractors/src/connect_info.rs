//! `ConnectInfo<T>`: a typed view of the connection, for `T` = `SocketAddr`, `PeerAddr`,
//! `ConnInfo`, or any other [`FromConnInfo`] type.

use std::net::SocketAddr;

use http::StatusCode;
use tako_rs_core::conn_info::ConnInfo;
use tako_rs_core::conn_info::PeerAddr;
use tako_rs_core::extractors::Entries;
use tako_rs_core::extractors::Ready;
use tako_rs_core::responder::Responder;

/// A view that `ConnectInfo<T>` can build from the connection's `ConnInfo`.
pub trait FromConnInfo: Sized {
  /// `None` when the transport cannot supply this view, which rejects the request.
  fn from_conn_info(info: &ConnInfo) -> Option<Self>;
}

impl FromConnInfo for ConnInfo {
  fn from_conn_info(info: &ConnInfo) -> Option<Self> {
    Some(info.clone())
  }
}

impl FromConnInfo for SocketAddr {
  fn from_conn_info(info: &ConnInfo) -> Option<Self> {
    match &info.peer {
      PeerAddr::Ip(addr) => Some(*addr),
      _ => None,
    }
  }
}

impl FromConnInfo for PeerAddr {
  fn from_conn_info(info: &ConnInfo) -> Option<Self> {
    Some(info.peer.clone())
  }
}

pub struct ConnectInfo<T>(pub T);

/// No `ConnInfo` on the request, or the transport cannot supply `T`; responds 500.
#[derive(Debug)]
pub struct ConnectInfoMissing;

impl ConnectInfoMissing {
  const MESSAGE: &'static str = "connection info unavailable for this request";
}

impl std::fmt::Display for ConnectInfoMissing {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(Self::MESSAGE)
  }
}

impl std::error::Error for ConnectInfoMissing {}

impl Responder for ConnectInfoMissing {
  fn into_response(self) -> tako_rs_core::types::Response {
    tako_rs_core::responder::FrameworkGenerated::mark(
      (StatusCode::INTERNAL_SERVER_ERROR, Self::MESSAGE).into_response(),
    )
  }
}

fn extract<T: FromConnInfo>(ext: &http::Extensions) -> Result<T, ConnectInfoMissing> {
  let info = ext.get::<ConnInfo>().ok_or(ConnectInfoMissing)?;
  T::from_conn_info(info).ok_or(ConnectInfoMissing)
}

tako_rs_core::head_extractor! {
  impl<'a, T> ConnectInfo<T> where [T: FromConnInfo + Send + 'a] {
    type Error = ConnectInfoMissing;
    const ENTRIES: Entries = Entries::CONN;
    const READY: Ready = Ready::Always;
    |head| extract::<T>(head.extensions).map(ConnectInfo)
  }
}
