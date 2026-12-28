use anyhow::Result;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;
use tako::signals::Signal;
use tako::signals::app_signals;
use tako::signals::ids;
use tako::types::Request;
use tokio::sync::broadcast::error::RecvError;

async fn hello(_: Request) -> impl Responder {
  "Hello from signals example".into_response()
}

fn init_signals() {
  let arbiter = app_signals();

  // Simple callback-style handler for server start
  arbiter.on(ids::SERVER_STARTED, |signal: Signal| async move {
    println!("[signals-basic] server.started: {:?}", signal.metadata);
  });

  // Stream-style listener for completed requests
  let mut rx = arbiter.subscribe(ids::REQUEST_COMPLETED);
  tokio::spawn(async move {
    loop {
      let signal = match rx.recv().await {
        Ok(signal) => signal,
        Err(RecvError::Lagged(missed)) => {
          println!("[signals-basic] missed {missed} requests");
          continue;
        }
        Err(RecvError::Closed) => break,
      };
      let method = signal.metadata.get("method").cloned().unwrap_or_default();
      let path = signal.metadata.get("path").cloned().unwrap_or_default();
      let status = signal.metadata.get("status").cloned().unwrap_or_default();

      println!(
        "[signals-basic] request.completed: {} {} -> {}",
        method, path, status
      );
    }
  });
}

#[tokio::main]
async fn main() -> Result<()> {
  // Initialize signal listeners before starting the server
  init_signals();

  let mut router = Router::new();
  router.route(Method::GET, "/", hello);

  Server::builder()
    .multi_threaded(Backend::Tokio)
    .on_current_runtime()
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)
    .await?;

  Ok(())
}
