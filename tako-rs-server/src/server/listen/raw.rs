//! The raw handlers' listeners, once for every worker model: its runtime picks the stream types,
//! its locality whether the handler's future must be `Send`.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
#[cfg(feature = "udp")]
use std::sync::Arc;

use super::Kind;
use super::Listen;
use super::Mode;
#[cfg(feature = "http3")]
use super::Quic;
#[cfg(unix)]
use super::RawUnix;
use super::Spec;
use super::Tcp;
#[cfg(feature = "udp")]
use super::Udp;
use super::sealed;
use crate::server::backend::sealed::Sealed;
use crate::server::handler::HandlerFuture;

impl<M, F, Fut> sealed::IntoSpec<M> for Tcp<F>
where
  M: Mode,
  F: Fn(<M::Runtime as Sealed>::TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = io::Result<()>> + HandlerFuture<M::Locality>,
{
  fn into_spec(self) -> Spec<M::Runtime> {
    let handler = self.0;
    let handler = Fut::handler(move |(stream, peer)| handler(stream, peer));
    Spec(Kind::Tcp(handler))
  }
}

impl<M, F, Fut> Listen<M> for Tcp<F>
where
  M: Mode,
  F: Fn(<M::Runtime as Sealed>::TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = io::Result<()>> + HandlerFuture<M::Locality>,
{
}

#[cfg(unix)]
impl<M, F, Fut> sealed::IntoSpec<M> for RawUnix<F>
where
  M: Mode,
  F: Fn(<M::Runtime as Sealed>::UnixStream, tako_rs_core::conn_info::UnixPeerAddr) -> Fut
    + Send
    + Sync
    + 'static,
  Fut: Future<Output = io::Result<()>> + HandlerFuture<M::Locality>,
{
  fn into_spec(self) -> Spec<M::Runtime> {
    let handler = self.0;
    let handler = Fut::handler(move |(stream, peer)| handler(stream, peer));
    Spec(Kind::RawUnix(handler))
  }
}

#[cfg(unix)]
impl<M, F, Fut> Listen<M> for RawUnix<F>
where
  M: Mode,
  F: Fn(<M::Runtime as Sealed>::UnixStream, tako_rs_core::conn_info::UnixPeerAddr) -> Fut
    + Send
    + Sync
    + 'static,
  Fut: Future<Output = io::Result<()>> + HandlerFuture<M::Locality>,
{
}

#[cfg(feature = "udp")]
impl<M, F, Fut> sealed::IntoSpec<M> for Udp<F>
where
  M: Mode,
  F: Fn(Vec<u8>, SocketAddr, Arc<<M::Runtime as Sealed>::UdpSocket>) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + HandlerFuture<M::Locality>,
{
  fn into_spec(self) -> Spec<M::Runtime> {
    let handler = self.0;
    let handler = Fut::handler(move |(data, peer, socket)| handler(data, peer, socket));
    Spec(Kind::Udp(handler))
  }
}

#[cfg(feature = "udp")]
impl<M, F, Fut> Listen<M> for Udp<F>
where
  M: Mode,
  F: Fn(Vec<u8>, SocketAddr, Arc<<M::Runtime as Sealed>::UdpSocket>) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + HandlerFuture<M::Locality>,
{
}

#[cfg(feature = "http3")]
impl<M, F, Fut> sealed::IntoSpec<M> for Quic<F>
where
  M: Mode,
  F: Fn(crate::RawQuicSession) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + HandlerFuture<M::Locality>,
{
  fn into_spec(self) -> Spec<M::Runtime> {
    let Self(cert, handler) = self;
    Spec(Kind::Quic(cert, Fut::handler(handler)))
  }
}

#[cfg(feature = "http3")]
impl<M, F, Fut> Listen<M> for Quic<F>
where
  M: Mode,
  F: Fn(crate::RawQuicSession) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + HandlerFuture<M::Locality>,
{
}
