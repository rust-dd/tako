#![cfg(feature = "compio")]

use std::sync::Arc;
use std::time::Duration;

use compio::io::AsyncRead;
use tako_rs_core::router::Router;
use tako_rs_server::Backend;
use tako_rs_server::Server;
use tako_rs_server::ServerBuilder;
use tako_rs_server::ServerConfig;
use tako_rs_server::Tcp;
use tako_rs_server::ThreadPerCore;

#[test]
fn compio_raw_tcp_waits_for_capacity_and_shutdown_cancels_the_active_handler() {
  compio::runtime::Runtime::new().unwrap().block_on(async {
    let (started, mut received) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let handler_release = release.clone();
    let handle = limited_server()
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

    let _first = std::net::TcpStream::connect(address).unwrap();
    receive(&mut received).await;

    let mut second = compio::net::TcpStream::connect(address).await.unwrap();
    assert!(
      compio::time::timeout(Duration::from_millis(75), received.recv())
        .await
        .is_err()
    );

    release.add_permits(1);
    receive(&mut received).await;

    handle.trigger();
    compio::time::timeout(Duration::from_secs(1), handle.result())
      .await
      .unwrap()
      .unwrap();
    let compio::BufResult(result, _) =
      compio::time::timeout(Duration::from_secs(1), second.read(vec![0]))
        .await
        .unwrap();
    assert_eq!(result.unwrap(), 0);
  });
}

#[cfg(unix)]
#[test]
fn compio_raw_unix_waits_for_capacity_and_shutdown_cancels_the_active_handler() {
  compio::runtime::Runtime::new().unwrap().block_on(async {
    let path = std::env::temp_dir().join(format!("tako-compio-limit-{}.sock", std::process::id()));
    let (started, mut received) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let handler_release = release.clone();
    let handler = move |stream: compio::net::UnixStream, _: tako_rs_server::UnixPeerAddr| {
      let started = started.clone();
      let release = handler_release.clone();
      async move {
        started.send(()).unwrap();
        release.acquire().await.unwrap().forget();
        drop(stream);
        Ok(())
      }
    };
    let server = Server::builder()
      .thread_per_core(Backend::Compio)
      .workers(1)
      .config(limits())
      .listen(
        tako_rs_server::RawUnix(handler),
        tako_rs_server::Unix(path.clone()),
      )
      .start(Router::new())
      .unwrap();

    let _first = loop {
      if let Ok(stream) = std::os::unix::net::UnixStream::connect(&path) {
        break stream;
      }
      compio::time::sleep(Duration::from_millis(5)).await;
    };
    receive(&mut received).await;

    let mut second = compio::net::UnixStream::connect(&path).await.unwrap();
    assert!(
      compio::time::timeout(Duration::from_millis(75), received.recv())
        .await
        .is_err()
    );

    release.add_permits(1);
    receive(&mut received).await;

    server.trigger();
    compio::time::timeout(Duration::from_secs(1), server.result())
      .await
      .unwrap()
      .unwrap();
    let compio::BufResult(result, _) =
      compio::time::timeout(Duration::from_secs(1), second.read(vec![0]))
        .await
        .unwrap();
    assert_eq!(result.unwrap(), 0);
    assert!(
      !path.exists(),
      "the server removes the socket file it bound"
    );
  });
}

#[cfg(feature = "udp")]
#[test]
fn compio_raw_udp_drops_excess_datagrams_and_resumes_after_capacity_returns() {
  compio::runtime::Runtime::new().unwrap().block_on(async {
    let (started, mut received) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let handler_release = release.clone();
    let handle = limited_server()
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
    let address = handle.local_addr().unwrap();
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();

    socket.send_to(b"first", address).unwrap();
    assert_eq!(receive(&mut received).await, b"first");

    for _ in 0..32 {
      socket.send_to(b"excess", address).unwrap();
    }
    assert!(
      compio::time::timeout(Duration::from_millis(75), received.recv())
        .await
        .is_err()
    );

    release.add_permits(1);
    compio::time::sleep(Duration::from_millis(20)).await;
    socket.send_to(b"after", address).unwrap();
    assert_eq!(receive(&mut received).await, b"after");

    handle.trigger();
    compio::time::timeout(Duration::from_secs(1), handle.result())
      .await
      .unwrap()
      .unwrap();
  });
}

fn limits() -> ServerConfig {
  ServerConfig {
    max_connections: Some(1),
    drain_timeout: Duration::from_millis(20),
    ..ServerConfig::default()
  }
}

fn limited_server() -> ServerBuilder<ThreadPerCore<tako_rs_server::Compio>> {
  Server::builder()
    .thread_per_core(Backend::Compio)
    .workers(1)
    .config(limits())
}

async fn receive<T>(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
  compio::time::timeout(Duration::from_secs(1), receiver.recv())
    .await
    .unwrap()
    .unwrap()
}
