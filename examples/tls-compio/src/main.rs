//! TLS example using compio runtime.
//!
//! Run with: cargo run --manifest-path examples/Cargo.toml -p tls-compio --features compio
//!
//! Requires cert.pem and key.pem in the working directory.
//! Generate self-signed certs for testing:
//!   openssl req -x509 -newkey rsa:2048 -keyout key.pem -out cert.pem -days 365 -nodes -subj '/CN=localhost'

use anyhow::Result;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::TlsCert;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Tls;
use tako::types::Request;

async fn hello(_: Request) -> impl Responder {
  "Hello, Secure Compio World!"
}

async fn health(_: Request) -> impl Responder {
  (http::StatusCode::OK, "OK")
}

fn main() -> Result<()> {
  let mut router = Router::new();
  router.route(Method::GET, "/", hello);
  router.route(Method::GET, "/health", health);

  println!("TLS (compio) server running at https://127.0.0.1:8443");

  Server::builder()
    .thread_per_core(Backend::Compio)
    .listen(
      Tls(TlsCert::pem_paths("cert.pem", "key.pem")),
      "127.0.0.1:8443",
    )
    .serve(router)?;

  Ok(())
}
