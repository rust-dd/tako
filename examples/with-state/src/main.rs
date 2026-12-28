use anyhow::Result;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::extractors::state::State;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;

async fn hello_world(
  State(names): State<Vec<&'static str>>,
  State(age): State<u32>,
  State(city): State<&'static str>,
) -> impl Responder {
  format!(
    "Hello , World! Names: {:?}, Age: {}, City: {}",
    names, age, city
  )
  .into_response()
}

fn main() -> Result<()> {
  let mut router = Router::new();
  router.with_state(vec!["Alice", "Bob", "Charlie"]);
  router.with_state(25_u32);
  router.with_state("New York");
  router.route(Method::GET, "/", hello_world);

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;

  Ok(())
}
