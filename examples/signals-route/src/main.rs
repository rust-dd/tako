use anyhow::Result;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::extractors::state::State;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;
use tako::signals::Signal;
use tako::signals::SignalArbiter;

async fn route_handler(State(bus): State<SignalArbiter>) -> impl Responder {
  bus
    .emit(Signal::new("routes.hit").meta("path", "/route"))
    .await;

  "Route-level signals for /route".into_response()
}

fn init_route_signals(router: &mut Router) {
  // Expose the router-level arbiter to handlers via State<SignalArbiter>
  let arbiter = router.signal_arbiter();
  router.with_state(arbiter.clone());

  // Log all route-level hits
  router.on_signal("routes.hit", |signal: Signal| async move {
    if let Some(path) = signal.metadata.get("path") {
      println!("[signals-route] routes.hit for path: {}", path);
    }
  });
}

fn main() -> Result<()> {
  let mut router = Router::new();
  init_route_signals(&mut router);

  router.route(Method::GET, "/route", route_handler);

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;

  Ok(())
}
