use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use rustls::pki_types::CertificateDer;

pub struct Client {
  pub sender: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
  pub connection: quinn::Connection,
  endpoint: quinn::Endpoint,
  driver: tokio::task::JoinHandle<h3::error::ConnectionError>,
}

impl Client {
  pub async fn new(address: SocketAddr, certificate: CertificateDer<'static>) -> Self {
    let tls = super::tls::client(certificate, b"h3");
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(
      quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    )));
    let connection = endpoint
      .connect(address, "localhost")
      .unwrap()
      .await
      .unwrap();
    let (mut driver, sender) = h3::client::new(h3_quinn::Connection::new(connection.clone()))
      .await
      .unwrap();
    let driver =
      tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
    Self {
      sender,
      connection,
      endpoint,
      driver,
    }
  }

  pub async fn close(self) {
    self.connection.close(0u32.into(), b"finished");
    self.endpoint.close(0u32.into(), b"finished");
    self.driver.await.unwrap();
  }
}
