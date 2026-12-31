//! Echo server for the Autobahn `fuzzingclient` suite.
//!
//! Echoes every text and binary message on `127.0.0.1:9001`. The argument is the runtime,
//! `tokio` or `compio`.

use tako::Backend;
use tako::Method;
use tako::Server;
use tako::responder::Responder;
use tako::server::Http1;
use tako::types::Request;
use tako::ws::WebSocketUpgrade;

const ADDRESS: &str = "127.0.0.1:9001";

async fn echo(req: Request) -> impl Responder {
  WebSocketUpgrade::new(req, |mut ws| async move {
    while let Some(Ok(message)) = ws.recv().await {
      if (message.is_text() || message.is_binary()) && ws.send(message).await.is_err() {
        break;
      }
    }
  })
}

fn main() {
  let mut router = tako::router::Router::new();
  router.route(Method::GET, "/", echo);

  let server = Server::builder();
  let served = match std::env::args().nth(1).as_deref() {
    None | Some("tokio") => server
      .thread_per_core(Backend::Tokio)
      .listen(Http1, ADDRESS)
      .serve(router),
    Some("compio") => server
      .thread_per_core(Backend::Compio)
      .listen(Http1, ADDRESS)
      .serve(router),
    Some(other) => panic!("unknown runtime {other}: tokio | compio"),
  };
  served.expect("HTTP server failed");
}
