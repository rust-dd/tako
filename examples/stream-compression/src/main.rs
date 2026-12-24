use anyhow::Result;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::plugins::compression::CompressionBuilder;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;
use tako::types::Request;

use crate::text::TEXT;

mod text;

pub async fn compression(mut _req: Request) -> impl Responder {
  TEXT.into_response()
}

fn main() -> Result<()> {
  let mut router = Router::new();
  router.route(Method::GET, "/", compression);

  router.plugin(
    CompressionBuilder::new()
      .enable_gzip(true)
      .enable_brotli(true)
      .enable_stream(true)
      //.enable_zstd(true)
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
