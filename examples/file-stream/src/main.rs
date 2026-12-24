use anyhow::Result;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::file_stream::FileStream;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;
use tako::types::Request;
use tokio::fs::File;
use tokio_util::io::ReaderStream;

async fn serve_file(_: Request) -> impl Responder {
  let file = File::open("test.txt").await.unwrap();
  let stream = ReaderStream::new(file);
  let file_stream = FileStream::new(stream, Some("test.txt".to_string()), None);
  file_stream.into_response()
}

fn main() -> Result<()> {
  let mut router = Router::new();
  router.route(Method::GET, "/file", serve_file);

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;
  Ok(())
}
