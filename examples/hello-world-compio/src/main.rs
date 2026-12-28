use anyhow::Result;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;

async fn hello_world() -> impl Responder {
  "Hello, World!".into_response()
}

fn main() -> Result<()> {
  let mut router = Router::new();
  router.route(Method::GET, "/", hello_world);

  Server::builder()
    .thread_per_core(Backend::Compio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;

  Ok(())
}
