//! Chat rooms over WebSocket, which anyone can also follow over Server-Sent Events. The
//! tutorial "Realtime over WebSocket" goes through it.

mod app;
mod room;

use tako::Backend;
use tako::Server;
use tako::ServerError;
use tako::server::DrainSignal;
use tako::server::Http1;

fn main() -> Result<(), ServerError> {
  let drain = DrainSignal::new();
  let router = app::router(drain.clone());

  let address = std::env::var("LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
  println!("chat on http://{address}");
  Server::builder()
    .thread_per_core(Backend::Tokio)
    .drain_signal(drain)
    .listen(Http1, address)
    .serve(router)
}
