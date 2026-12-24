//! HTTP/3 over QUIC on the compio runtime, driven by `compio-quic`.

use std::future::Future;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use compio::quic::Connection;
use compio::quic::Endpoint;
use futures_util::FutureExt;
use futures_util::StreamExt;
use futures_util::future::Either;
use futures_util::stream::FuturesUnordered;
use tako_rs_core::router::Router;
use tako_rs_core::types::BoxError;
use tokio_util::sync::CancellationToken;

use crate::ServerConfig;
use crate::h3_common::sessions::Accepted;
use crate::h3_common::sessions::Sessions;
use crate::quic::BoundEndpoint;
use crate::quic::QuicApp;
use crate::server_quic::on_compio::accept_loop;

pub(crate) async fn run_endpoint(
  bound: BoundEndpoint<Endpoint>,
  router: Arc<Router>,
  signal: impl Future<Output = ()>,
  config: ServerConfig,
) -> Result<(), BoxError> {
  #[cfg(feature = "plugins")]
  router.setup_plugins_once()?;
  let serve = move |conn, remote_addr, shutdown, goaway_grace| {
    let router = router.clone();
    async move {
      if let Err(e) = handle_connection(conn, router, remote_addr, shutdown, goaway_grace).await {
        tracing::error!("HTTP/3 connection error: {e}");
      }
    }
  };
  accept_loop(bound, signal, config, QuicApp::H3, serve).await
}

/// Serves one connection until the peer closes it or shutdown sends GOAWAY, then gives requests
/// `goaway_grace` to finish; an accepted WebTransport session takes the connection over.
async fn handle_connection(
  conn: Connection,
  router: Arc<Router>,
  remote_addr: SocketAddr,
  shutdown: CancellationToken,
  goaway_grace: Duration,
) -> Result<(), BoxError> {
  let mut h3_conn = crate::h3_common::connection::accept(conn).await?;
  // Request tasks stay on this thread, so their connection handle needs no atomic refcount.
  let router = Rc::new(router);
  let mut requests = FuturesUnordered::new();
  let mut sessions = Sessions::new();

  let session = loop {
    let event = {
      let accept = std::pin::pin!(h3_conn.accept());
      let session = std::pin::pin!(sessions.recv());
      let cancelled = std::pin::pin!(shutdown.cancelled());
      match futures_util::future::select(futures_util::future::select(accept, session), cancelled)
        .await
      {
        Either::Left((Either::Left((result, _)), _)) => Event::Request(result),
        Either::Left((Either::Right((session, _)), _)) => Event::Session(Box::new(session)),
        Either::Right(_) => Event::Shutdown,
      }
    };
    match event {
      Event::Request(Ok(Some(resolver))) => {
        let router = router.clone();
        let sessions = sessions.sender();
        requests.push(compio::runtime::spawn(async move {
          match resolver.resolve_request().await {
            Ok((req, stream)) => {
              if let Err(e) = sessions.serve(req, stream, &router, remote_addr).await {
                tracing::error!("HTTP/3 request error: {e}");
              }
            }
            Err(e) => {
              tracing::error!("HTTP/3 request resolve error: {e}");
            }
          }
        }));
        while requests.next().now_or_never().flatten().is_some() {}
      }
      Event::Request(Ok(None)) => break None,
      Event::Request(Err(e)) => {
        tracing::error!("HTTP/3 accept error: {e}");
        break None;
      }
      Event::Session(session) => break Some(*session),
      Event::Shutdown => {
        // GOAWAY(0): the peer must not start new requests, while streams
        // already in flight keep draining below.
        if let Err(e) = h3_conn.shutdown(0).await {
          tracing::debug!("HTTP/3 GOAWAY error: {e}");
        }
        break None;
      }
    }
  };

  if let Some(session) = session {
    session
      .run(
        h3_conn,
        router.as_ref().clone(),
        remote_addr,
        &shutdown,
        goaway_grace,
      )
      .await;
  }

  if compio::time::timeout(goaway_grace, async {
    while requests.next().await.is_some() {}
  })
  .await
  .is_err()
  {
    tracing::debug!(
      "HTTP/3 connection grace ({:?}) elapsed; aborting {} request task(s)",
      goaway_grace,
      requests.len()
    );
    for request in requests {
      request.cancel().await;
    }
  }

  Ok(())
}

enum Event<R> {
  Request(Result<Option<R>, h3::error::ConnectionError>),
  Session(Box<Accepted>),
  Shutdown,
}
