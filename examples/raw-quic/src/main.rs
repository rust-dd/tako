use anyhow::Result;
use tako::Backend;
use tako::Server;
use tako::TlsCert;
use tako::router::Router;
use tako::server::Quic;
use tako::server::RawQuicSession;
use tokio::io::AsyncWriteExt;

async fn handle_session(session: RawQuicSession) {
  let remote = session.remote_address();
  println!("New QUIC session from {remote}");

  loop {
    tokio::select! {
      result = session.accept_bi() => match result {
        Ok(stream) => {
          println!("[{remote}] New bidirectional stream");
          tokio::spawn(async move {
            let (mut send, mut recv) = stream.split();
            if let Ok(n) = tokio::io::copy(&mut recv, &mut send).await {
              println!("[stream] Echoed {n} bytes");
            }
            let _ = send.shutdown().await;
          });
        }
        Err(e) => {
          println!("[{remote}] Connection closed: {e}");
          break;
        }
      },
      result = session.read_datagram() => match result {
        Ok(data) => {
          println!("[{remote}] Datagram: {} bytes", data.len());
          let _ = session.send_datagram(data);
        }
        Err(e) => {
          println!("[{remote}] Connection closed: {e}");
          break;
        }
      },
    }
  }

  println!("Session closed: {remote}");
}

fn main() -> Result<()> {
  tracing_subscriber::fmt::init();

  println!("Raw QUIC echo server on [::]:4433");
  println!("Requires TLS certificates: cert.pem and key.pem");
  println!();
  println!("Generate self-signed certs for testing:");
  println!("  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \\");
  println!("    -keyout key.pem -out cert.pem -days 365 -nodes -subj '/CN=localhost'");

  let cert = TlsCert::pem_paths("cert.pem", "key.pem");
  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Quic(cert, handle_session), "[::]:4433")
    .serve(Router::new())?;

  Ok(())
}
