//! The raw handlers' listeners, once per runtime: a Tokio listener's handler futures are `Send`,
//! a compio listener's need not be.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use super::Kind;
use super::Listen;
#[cfg(feature = "http3")]
use super::Quic;
#[cfg(unix)]
use super::RawUnix;
use super::Spec;
use super::Tcp;
#[cfg(feature = "udp")]
use super::Udp;
use super::sealed;
#[cfg(feature = "compio")]
use crate::server::backend::Compio;
use crate::server::backend::Tokio;

impl<F, Fut> sealed::IntoSpec<Tokio> for Tcp<F>
where
  F: Fn(tokio::net::TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = io::Result<()>> + Send + 'static,
{
  fn into_spec(self) -> Spec<Tokio> {
    let handler = self.0;
    let handler: crate::server::backend::TokioTcpHandler = Arc::new(move |stream, peer| {
      let served: Pin<Box<dyn Future<Output = io::Result<()>> + Send>> =
        Box::pin(handler(stream, peer));
      served
    });
    Spec(Kind::Tcp(handler))
  }
}

impl<F, Fut> Listen<Tokio> for Tcp<F>
where
  F: Fn(tokio::net::TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = io::Result<()>> + Send + 'static,
{
}

#[cfg(feature = "compio")]
impl<F, Fut> sealed::IntoSpec<Compio> for Tcp<F>
where
  F: Fn(compio::net::TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = io::Result<()>> + 'static,
{
  fn into_spec(self) -> Spec<Compio> {
    let handler = self.0;
    let handler: crate::server::backend::CompioTcpHandler = Arc::new(move |stream, peer| {
      let served: Pin<Box<dyn Future<Output = io::Result<()>>>> = Box::pin(handler(stream, peer));
      served
    });
    Spec(Kind::Tcp(handler))
  }
}

#[cfg(feature = "compio")]
impl<F, Fut> Listen<Compio> for Tcp<F>
where
  F: Fn(compio::net::TcpStream, SocketAddr) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = io::Result<()>> + 'static,
{
}

#[cfg(feature = "udp")]
impl<F, Fut> sealed::IntoSpec<Tokio> for Udp<F>
where
  F: Fn(Vec<u8>, SocketAddr, Arc<tokio::net::UdpSocket>) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  fn into_spec(self) -> Spec<Tokio> {
    let handler = self.0;
    let handler: crate::server::backend::TokioUdpHandler = Arc::new(move |data, peer, socket| {
      let served: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(handler(data, peer, socket));
      served
    });
    Spec(Kind::Udp(handler))
  }
}

#[cfg(feature = "udp")]
impl<F, Fut> Listen<Tokio> for Udp<F>
where
  F: Fn(Vec<u8>, SocketAddr, Arc<tokio::net::UdpSocket>) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
}

#[cfg(all(feature = "udp", feature = "compio"))]
impl<F, Fut> sealed::IntoSpec<Compio> for Udp<F>
where
  F: Fn(Vec<u8>, SocketAddr, Arc<compio::net::UdpSocket>) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + 'static,
{
  fn into_spec(self) -> Spec<Compio> {
    let handler = self.0;
    let handler: crate::server::backend::CompioUdpHandler = Arc::new(move |data, peer, socket| {
      let served: Pin<Box<dyn Future<Output = ()>>> = Box::pin(handler(data, peer, socket));
      served
    });
    Spec(Kind::Udp(handler))
  }
}

#[cfg(all(feature = "udp", feature = "compio"))]
impl<F, Fut> Listen<Compio> for Udp<F>
where
  F: Fn(Vec<u8>, SocketAddr, Arc<compio::net::UdpSocket>) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + 'static,
{
}

#[cfg(unix)]
impl<F, Fut> sealed::IntoSpec<Tokio> for RawUnix<F>
where
  F: Fn(tokio::net::UnixStream, tako_rs_core::conn_info::UnixPeerAddr) -> Fut
    + Send
    + Sync
    + 'static,
  Fut: Future<Output = io::Result<()>> + Send + 'static,
{
  fn into_spec(self) -> Spec<Tokio> {
    let handler = self.0;
    let handler: crate::server::backend::TokioUnixHandler = Arc::new(move |stream, peer| {
      let served: Pin<Box<dyn Future<Output = io::Result<()>> + Send>> =
        Box::pin(handler(stream, peer));
      served
    });
    Spec(Kind::RawUnix(handler))
  }
}

#[cfg(unix)]
impl<F, Fut> Listen<Tokio> for RawUnix<F>
where
  F: Fn(tokio::net::UnixStream, tako_rs_core::conn_info::UnixPeerAddr) -> Fut
    + Send
    + Sync
    + 'static,
  Fut: Future<Output = io::Result<()>> + Send + 'static,
{
}

#[cfg(all(unix, feature = "compio"))]
impl<F, Fut> sealed::IntoSpec<Compio> for RawUnix<F>
where
  F: Fn(compio::net::UnixStream, tako_rs_core::conn_info::UnixPeerAddr) -> Fut
    + Send
    + Sync
    + 'static,
  Fut: Future<Output = io::Result<()>> + 'static,
{
  fn into_spec(self) -> Spec<Compio> {
    let handler = self.0;
    let handler: crate::server::backend::CompioUnixHandler = Arc::new(move |stream, peer| {
      let served: Pin<Box<dyn Future<Output = io::Result<()>>>> = Box::pin(handler(stream, peer));
      served
    });
    Spec(Kind::RawUnix(handler))
  }
}

#[cfg(all(unix, feature = "compio"))]
impl<F, Fut> Listen<Compio> for RawUnix<F>
where
  F: Fn(compio::net::UnixStream, tako_rs_core::conn_info::UnixPeerAddr) -> Fut
    + Send
    + Sync
    + 'static,
  Fut: Future<Output = io::Result<()>> + 'static,
{
}

#[cfg(feature = "http3")]
impl<F, Fut> sealed::IntoSpec<Tokio> for Quic<F>
where
  F: Fn(crate::RawQuicSession) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  fn into_spec(self) -> Spec<Tokio> {
    let Self(cert, handler) = self;
    let handler = crate::quic::QuicHandler::Shared(Arc::new(move |session| {
      Box::pin(handler(session)) as crate::quic::SendTask
    }));
    Spec(Kind::Quic(cert, handler))
  }
}

#[cfg(feature = "http3")]
impl<F, Fut> Listen<Tokio> for Quic<F>
where
  F: Fn(crate::RawQuicSession) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
}

#[cfg(all(feature = "http3", feature = "compio"))]
impl<F, Fut> sealed::IntoSpec<Compio> for Quic<F>
where
  F: Fn(crate::RawQuicSession) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + 'static,
{
  fn into_spec(self) -> Spec<Compio> {
    let Self(cert, handler) = self;
    let handler = crate::quic::QuicHandler::Local(Arc::new(move |session| {
      Box::pin(handler(session)) as crate::quic::LocalTask
    }));
    Spec(Kind::Quic(cert, handler))
  }
}

#[cfg(all(feature = "http3", feature = "compio"))]
impl<F, Fut> Listen<Compio> for Quic<F>
where
  F: Fn(crate::RawQuicSession) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = ()> + 'static,
{
}
