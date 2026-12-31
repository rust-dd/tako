use tako::Backend;
use tako::Method;
use tako::Server;
use tako::StatusCode;
use tako::file_stream::FileStream;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;

async fn serve_file() -> Result<impl Responder, StatusCode> {
  let file = FileStream::from_path("test.txt").await;
  file.map_err(|_| StatusCode::NOT_FOUND)
}

fn main() -> anyhow::Result<()> {
  let mut router = Router::new();
  router.route(Method::GET, "/file", serve_file);

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;
  Ok(())
}
