//! Echo server for the Autobahn `fuzzingclient` suite on the compio runtime.
//!
//! Listens on `127.0.0.1:9001` and echoes every text and binary message.

use tako::Backend;
use tako::Method;
use tako::Server;
use tako::responder::Responder;
use tako::server::Http1;
use tako::types::Request;
use tako::ws::WebSocketUpgrade;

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

  println!("autobahn-echo-compio listening on ws://127.0.0.1:9001");
  Server::builder()
    .thread_per_core(Backend::Compio)
    .listen(Http1, "127.0.0.1:9001")
    .serve(router)
    .expect("HTTP server failed");
}
