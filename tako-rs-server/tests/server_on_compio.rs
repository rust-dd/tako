#![cfg(feature = "compio")]

use tako_rs_server::Backend;
use tako_rs_server::Compio;
use tako_rs_server::Server;
use tako_rs_server::ServerBuilder;
use tako_rs_server::ThreadPerCore;

mod server;

/// Serves on one thread of its own; the test and its clients stay on Tokio.
fn builder() -> ServerBuilder<ThreadPerCore<Compio>> {
  per_core().workers(1)
}

fn per_core() -> ServerBuilder<ThreadPerCore<Compio>> {
  Server::builder().thread_per_core(Backend::Compio)
}

#[cfg(unix)]
#[tokio::test]
async fn raw_unix_handler_echoes_and_drains() {
  use compio::BufResult;
  use compio::io::AsyncReadExt;
  use compio::io::AsyncWriteExt;
  use tako_rs_server::RawUnix;
  use tako_rs_server::UnixPeerAddr;

  let handler = |mut stream: compio::net::UnixStream, peer: UnixPeerAddr| async move {
    assert!(peer.path.is_none());
    let BufResult(result, buf) = stream.read_exact(vec![0u8; 4]).await;
    result?;
    let BufResult(result, _) = stream.write_all(buf).await;
    result
  };
  server::unix_http::check_raw_echo(|path| {
    builder()
      .listen(RawUnix(handler), path)
      .start(tako_rs_core::router::Router::new())
  })
  .await;
}
