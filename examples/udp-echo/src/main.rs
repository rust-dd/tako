use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use tako::Backend;
use tako::Server;
use tako::router::Router;
use tako::server::Udp;
use tokio::net::UdpSocket;

async fn echo(data: Vec<u8>, addr: SocketAddr, socket: Arc<UdpSocket>) {
  let msg = String::from_utf8_lossy(&data);
  println!("[{addr}] Received ({} bytes): {msg}", data.len());

  // Echo back
  let _ = socket.send_to(&data, addr).await;
}

fn main() -> Result<()> {
  tracing_subscriber::fmt::init();

  println!("Starting UDP echo server on 127.0.0.1:9000");
  println!("Send datagrams with: echo -n 'hello' | nc -u 127.0.0.1 9000");

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Udp(echo), "127.0.0.1:9000")
    .serve(Router::new())?;

  Ok(())
}
