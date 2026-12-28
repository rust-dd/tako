//! The raw listeners' handlers: a multi-threaded server's futures are `Send`, a thread-per-core
//! worker's stay on the worker that accepted their connection and need not be.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use futures_util::future::LocalBoxFuture;
use tako_rs_core::router::Local;
use tako_rs_core::router::Locality;
use tako_rs_core::router::Shared;

use super::backend::sealed::Sealed;

/// A raw listener's handler, called with `A`.
// `pub` in a private module: `HandlerFuture` names it.
pub enum RawHandler<A, T> {
  Shared(Arc<dyn Fn(A) -> BoxFuture<'static, T> + Send + Sync>),
  Local(Arc<dyn Fn(A) -> LocalBoxFuture<'static, T> + Send + Sync>),
}

impl<A, T> Clone for RawHandler<A, T> {
  fn clone(&self) -> Self {
    match self {
      Self::Shared(handler) => Self::Shared(Arc::clone(handler)),
      Self::Local(handler) => Self::Local(Arc::clone(handler)),
    }
  }
}

pub(crate) type TcpHandler<B> = RawHandler<(<B as Sealed>::TcpStream, SocketAddr), io::Result<()>>;

#[cfg(unix)]
pub(crate) type UnixHandler<B> = RawHandler<
  (
    <B as Sealed>::UnixStream,
    tako_rs_core::conn_info::UnixPeerAddr,
  ),
  io::Result<()>,
>;

#[cfg(feature = "udp")]
pub(crate) type UdpHandler<B> =
  RawHandler<(Vec<u8>, SocketAddr, Arc<<B as Sealed>::UdpSocket>), ()>;

#[cfg(feature = "http3")]
pub(crate) type QuicHandler = RawHandler<crate::RawQuicSession, ()>;

/// A raw handler's future on a server whose futures have locality `L`: a multi-threaded
/// server's must be `Send`, a thread-per-core worker's need not be.
pub trait HandlerFuture<L: Locality>: Future + Sized + 'static {
  #[doc(hidden)]
  fn handler<A: 'static>(
    call: impl Fn(A) -> Self + Send + Sync + 'static,
  ) -> RawHandler<A, Self::Output>;
}

impl<Fut: Future + Send + 'static> HandlerFuture<Shared> for Fut {
  fn handler<A: 'static>(
    call: impl Fn(A) -> Self + Send + Sync + 'static,
  ) -> RawHandler<A, Fut::Output> {
    RawHandler::Shared(Arc::new(move |args| Box::pin(call(args))))
  }
}

impl<Fut: Future + 'static> HandlerFuture<Local> for Fut {
  fn handler<A: 'static>(
    call: impl Fn(A) -> Self + Send + Sync + 'static,
  ) -> RawHandler<A, Fut::Output> {
    RawHandler::Local(Arc::new(move |args| Box::pin(call(args))))
  }
}

impl<A: Send + 'static, T: 'static> RawHandler<A, T> {
  /// Spawns the handler's task for `args`, which hands its output to `done`; a local one goes on
  /// the worker's `LocalSet`.
  pub(crate) fn spawn(
    &self,
    set: &mut tokio::task::JoinSet<()>,
    args: A,
    done: impl FnOnce(T) + Send + 'static,
  ) {
    match self {
      Self::Shared(handler) => {
        let handler = Arc::clone(handler);
        set.spawn(async move { done(handler(args).await) });
      }
      Self::Local(handler) => {
        let handler = Arc::clone(handler);
        set.spawn_local(async move { done(handler(args).await) });
      }
    }
  }
}

#[cfg(feature = "compio")]
impl<A, T> RawHandler<A, T> {
  /// The handler's future for `args`, polled on the calling thread.
  pub(crate) fn call_local(&self, args: A) -> LocalBoxFuture<'static, T> {
    match self {
      Self::Shared(handler) => handler(args),
      Self::Local(handler) => handler(args),
    }
  }
}
