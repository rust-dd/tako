use tako_rs_server::Backend;
use tako_rs_server::CurrentRuntime;
use tako_rs_server::Server;
use tako_rs_server::ServerBuilder;
use tako_rs_server::ThreadPerCore;
use tako_rs_server::Tokio;

mod server;

/// Serves in the runtime of the test.
fn builder() -> ServerBuilder<CurrentRuntime<Tokio>> {
  Server::builder()
    .multi_threaded(Backend::Tokio)
    .on_current_runtime()
}

fn per_core() -> ServerBuilder<ThreadPerCore<Tokio>> {
  Server::builder().thread_per_core(Backend::Tokio)
}

#[cfg(unix)]
#[tokio::test]
async fn raw_unix_handler_echoes_and_drains() {
  use tako_rs_server::RawUnix;
  use tako_rs_server::UnixPeerAddr;
  use tokio::io::AsyncReadExt;
  use tokio::io::AsyncWriteExt;

  let handler = |mut stream: tokio::net::UnixStream, _: UnixPeerAddr| async move {
    let mut buf = [0u8; 4];
    stream.read_exact(&mut buf).await?;
    stream.write_all(&buf).await
  };
  server::unix_http::check_raw_echo(|path| {
    builder()
      .listen(RawUnix(handler), path)
      .start(tako_rs_core::router::Router::new())
  })
  .await;
}
