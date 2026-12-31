use anyhow::Result;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::plugins::compression::CompressionBuilder;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;

async fn text() -> impl Responder {
  "This line is compressed while it is sent.\n".repeat(20_000)
}

fn main() -> Result<()> {
  let mut router = Router::new();
  router.route(Method::GET, "/", text);

  router.plugin(
    CompressionBuilder::new()
      .enable_gzip(true)
      .enable_brotli(true)
      .enable_stream(true)
      .min_size(1024)
      .brotli_level(9)
      .build(),
  );

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;

  Ok(())
}
