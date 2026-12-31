use http::StatusCode;
#[cfg(feature = "sse")]
use http_body_util::BodyExt;
use tako::redirect::Redirect;
use tako::responder::Responder;

#[cfg(feature = "sse")]
async fn body_str(resp: tako::types::Response) -> String {
  let bytes = resp.into_body().collect().await.unwrap().to_bytes();
  String::from_utf8(bytes.to_vec()).unwrap()
}

#[cfg(feature = "sse")]
#[tokio::test]
async fn sse_response_headers() {
  use bytes::Bytes;
  use futures_util::stream;
  use tako::sse::Sse;

  let sse = Sse::new(stream::iter(vec![Bytes::from("hello")]));
  let resp = sse.into_response();

  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(
    resp.headers().get("content-type").unwrap(),
    "text/event-stream"
  );
  assert_eq!(
    resp.headers().get("cache-control").unwrap(),
    "no-cache, no-store, must-revalidate"
  );
  assert!(!resp.headers().contains_key("connection"));
  assert_eq!(resp.headers().get("x-accel-buffering").unwrap(), "no");
}

#[cfg(feature = "sse")]
#[tokio::test]
async fn sse_body_format() {
  use bytes::Bytes;
  use futures_util::stream;
  use tako::sse::Sse;

  let sse = Sse::new(stream::iter(vec![
    Bytes::from("hello"),
    Bytes::from("world"),
  ]));
  let resp = sse.into_response();

  let body = body_str(resp).await;
  assert!(body.contains("data: hello\n\n"));
  assert!(body.contains("data: world\n\n"));
}

#[tokio::test]
async fn redirect_found() {
  let resp = Redirect::found("/home").into_response();
  assert_eq!(resp.status(), StatusCode::FOUND);
  assert_eq!(resp.headers().get("location").unwrap(), "/home");
}

#[tokio::test]
async fn redirect_see_other() {
  let resp = Redirect::see_other("/login").into_response();
  assert_eq!(resp.status(), StatusCode::SEE_OTHER);
  assert_eq!(resp.headers().get("location").unwrap(), "/login");
}

#[tokio::test]
async fn redirect_temporary() {
  let resp = Redirect::temporary("/new").into_response();
  assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
  assert_eq!(resp.headers().get("location").unwrap(), "/new");
}

#[tokio::test]
async fn redirect_permanent_moved() {
  let resp = Redirect::permanent_moved("/forever").into_response();
  assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
  assert_eq!(resp.headers().get("location").unwrap(), "/forever");
}

#[tokio::test]
async fn redirect_permanent() {
  let resp = Redirect::permanent("/forever").into_response();
  assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
  assert_eq!(resp.headers().get("location").unwrap(), "/forever");
}

#[tokio::test]
async fn redirect_struct_methods() {
  let r1 = Redirect::found("/a");
  let r2 = Redirect::with_status("/b", StatusCode::MOVED_PERMANENTLY);

  let resp1 = r1.into_response();
  assert_eq!(resp1.status(), StatusCode::FOUND);
  assert_eq!(resp1.headers().get("location").unwrap(), "/a");

  let resp2 = r2.into_response();
  assert_eq!(resp2.status(), StatusCode::MOVED_PERMANENTLY);
  assert_eq!(resp2.headers().get("location").unwrap(), "/b");
}
