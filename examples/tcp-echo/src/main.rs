use std::io;
use std::net::SocketAddr;

use anyhow::Result;
use tako::Backend;
use tako::Server;
use tako::router::Router;
use tako::server::Tcp;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

async fn echo(mut stream: TcpStream, addr: SocketAddr) -> io::Result<()> {
  println!("New connection from {addr}");
  let mut buf = vec![0u8; 4096];

  loop {
    let n = stream.read(&mut buf).await?;
    if n == 0 {
      println!("Connection closed: {addr}");
      break;
    }

    let received = String::from_utf8_lossy(&buf[..n]);
    println!("[{addr}] Received: {received}");

    // Echo back
    stream.write_all(&buf[..n]).await?;
  }

  Ok(())
}

fn main() -> Result<()> {
  tracing_subscriber::fmt::init();

  println!("Starting TCP echo server on 127.0.0.1:9001");
  println!("Connect with: nc 127.0.0.1 9001");

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Tcp(echo), "127.0.0.1:9001")
    .serve(Router::new())?;

  Ok(())
}
