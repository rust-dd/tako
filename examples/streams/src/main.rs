use std::convert::Infallible;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream;
use http::HeaderValue;
use http::header;
use http_body::Frame;
use tako::Backend;
use tako::Method;
use tako::Server;
use tako::body::TakoBody;
use tako::responder::Responder;
use tako::router::Router;
use tako::server::Http1;
use tako::sse::Sse;

const TEXT: HeaderValue = HeaderValue::from_static("text/plain; charset=utf-8");
const JSON_LINES: HeaderValue = HeaderValue::from_static("application/x-ndjson");

async fn numbers() -> impl Responder {
  let s = stream::iter(0u8..=9).then(|n| async move {
    tako::time::sleep(Duration::from_secs(1)).await;
    Ok::<_, Infallible>(Bytes::from(format!("{n}\n")))
  });

  ([(header::CONTENT_TYPE, TEXT)], TakoBody::from_stream(s))
}

/// Fails after four lines: the response is cut off, so the client sees that it is incomplete.
async fn json_ticks() -> impl Responder {
  let s = stream::unfold(0u64, |i| async move {
    tako::time::sleep(Duration::from_millis(500)).await;
    let line = if i < 4 {
      Ok(Frame::data(Bytes::from(format!("{{\"tick\":{i}}}\n"))))
    } else {
      Err(std::io::Error::other("boom"))
    };
    Some((line, i + 1))
  });

  (
    [(header::CONTENT_TYPE, JSON_LINES)],
    TakoBody::from_try_stream(s),
  )
}

async fn ticker() -> impl Responder {
  let s = stream::unfold(0u64, |i| async move {
    tako::time::sleep(Duration::from_secs(1)).await;
    Some((format!("tick: {i}"), i + 1))
  });

  Sse::new(s)
}

fn main() -> Result<()> {
  let mut router = Router::new();
  router.route(Method::GET, "/", numbers);
  router.route(Method::GET, "/json", json_ticks);
  router.route(Method::GET, "/events", ticker);

  Server::builder()
    .thread_per_core(Backend::Tokio)
    .listen(Http1, "127.0.0.1:8080")
    .serve(router)?;
  Ok(())
}
