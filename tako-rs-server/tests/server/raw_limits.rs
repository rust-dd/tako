use std::sync::Arc;
use std::time::Duration;

use tako_rs_core::router::Router;
use tako_rs_server::ServerConfig;
use tako_rs_server::Tcp;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

fn limits() -> ServerConfig {
  ServerConfig::default()
    .max_connections(Some(1))
    .drain_timeout(Duration::from_millis(20))
}

async fn receive<T>(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
  tokio::time::timeout(Duration::from_secs(1), receiver.recv())
    .await
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn raw_tcp_waits_for_capacity_and_shutdown_cancels_the_active_handler() {
  let (started, mut received) = tokio::sync::mpsc::unbounded_channel();
  let release = Arc::new(tokio::sync::Semaphore::new(0));
  let handler_release = release.clone();
  let handle = crate::builder()
    .config(limits())
    .listen(
      Tcp(move |stream, _| {
        let started = started.clone();
        let release = handler_release.clone();
        async move {
          started.send(()).unwrap();
          release.acquire().await.unwrap().forget();
          drop(stream);
          Ok(())
        }
      }),
      "127.0.0.1:0",
    )
    .start(Router::new())
    .unwrap();
  let address = handle.local_addr().unwrap();

  let _first = TcpStream::connect(address).await.unwrap();
  receive(&mut received).await;

  let mut second = TcpStream::connect(address).await.unwrap();
  assert!(
    tokio::time::timeout(Duration::from_millis(75), received.recv())
      .await
      .is_err(),
    "a second raw TCP handler started while max_connections was exhausted"
  );

  release.add_permits(1);
  receive(&mut received).await;

  handle.trigger();
  tokio::time::timeout(Duration::from_secs(1), handle.result())
    .await
    .unwrap()
    .unwrap();
  assert_eq!(second.read(&mut [0]).await.unwrap(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn raw_unix_waits_for_capacity_and_shutdown_cancels_the_active_handler() {
  let path = super::unix_http::socket_path("raw-limit");
  let (started, mut received) = tokio::sync::mpsc::unbounded_channel();
  let release = Arc::new(tokio::sync::Semaphore::new(0));
  let handler_release = release.clone();
  let server = crate::builder()
    .config(limits())
    .listen(
      tako_rs_server::RawUnix(move |stream, _| {
        let started = started.clone();
        let release = handler_release.clone();
        async move {
          started.send(()).unwrap();
          release.acquire().await.unwrap().forget();
          drop(stream);
          Ok(())
        }
      }),
      tako_rs_server::Unix(path.clone()),
    )
    .start(Router::new())
    .unwrap();

  let _first = tokio::net::UnixStream::connect(&path).await.unwrap();
  receive(&mut received).await;

  let mut second = tokio::net::UnixStream::connect(&path).await.unwrap();
  assert!(
    tokio::time::timeout(Duration::from_millis(75), received.recv())
      .await
      .is_err(),
    "a second raw Unix handler started while max_connections was exhausted"
  );

  release.add_permits(1);
  receive(&mut received).await;

  server.trigger();
  tokio::time::timeout(Duration::from_secs(1), server.result())
    .await
    .unwrap()
    .unwrap();
  assert_eq!(second.read(&mut [0]).await.unwrap(), 0);
  assert!(
    !path.exists(),
    "the server removes the socket file it bound"
  );
}

#[cfg(feature = "udp")]
#[tokio::test]
async fn raw_udp_drops_excess_datagrams_and_resumes_after_capacity_returns() {
  let (started, mut received) = tokio::sync::mpsc::unbounded_channel();
  let release = Arc::new(tokio::sync::Semaphore::new(0));
  let handler_release = release.clone();
  let handle = crate::builder()
    .config(limits())
    .listen(
      tako_rs_server::Udp(move |data, _, _| {
        let started = started.clone();
        let release = handler_release.clone();
        async move {
          started.send(data).unwrap();
          release.acquire().await.unwrap().forget();
        }
      }),
      "127.0.0.1:0",
    )
    .start(Router::new())
    .unwrap();
  let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
  let address = handle.local_addr().unwrap();

  socket.send_to(b"first", address).await.unwrap();
  assert_eq!(receive(&mut received).await, b"first");

  for _ in 0..32 {
    socket.send_to(b"excess", address).await.unwrap();
  }
  assert!(
    tokio::time::timeout(Duration::from_millis(75), received.recv())
      .await
      .is_err(),
    "UDP started excess handlers instead of dropping datagrams"
  );

  release.add_permits(1);
  tokio::time::sleep(Duration::from_millis(20)).await;
  socket.send_to(b"after", address).await.unwrap();
  assert_eq!(
    receive(&mut received).await,
    b"after",
    "datagrams received at capacity must not be queued for later handlers"
  );

  handle.trigger();
  tokio::time::timeout(Duration::from_secs(1), handle.result())
    .await
    .unwrap()
    .unwrap();
}
