use super::*;

#[cfg_attr(not(feature = "compio"), tokio::test)]
#[cfg_attr(feature = "compio", compio::test)]
async fn session_get_set_data() {
  use tako::middleware::session::Session;
  use tako::middleware::session::SessionMiddleware;

  let mut router = Router::new();
  router.route(Method::POST, "/set", |req: Request| async move {
    let session = req.extensions().get::<Session>().unwrap();
    session.set("counter", 42u32);
    "stored"
  });
  router.route(Method::GET, "/get", |req: Request| async move {
    let session = req.extensions().get::<Session>().unwrap();
    let val: Option<u32> = session.get("counter");
    format!("counter={}", val.unwrap_or(0))
  });
  router.wrap(SessionMiddleware::new());

  let client = TestClient::new(router);
  let resp = client.post("/set").send().await;
  assert_eq!(resp.status(), StatusCode::OK);

  assert!(client.cookie("tako_session").is_some());

  let resp = client.get("/get").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "counter=42");
}

#[cfg_attr(not(feature = "compio"), tokio::test)]
#[cfg_attr(feature = "compio", compio::test)]
async fn session_destroy_expires_cookie() {
  use tako::middleware::session::Session;
  use tako::middleware::session::SessionMiddleware;

  let mut router = Router::new();
  router.route(Method::POST, "/login", |req: Request| async move {
    let session = req.extensions().get::<Session>().unwrap();
    session.set("user", "alice");
    "hi"
  });
  router.route(Method::POST, "/logout", |req: Request| async move {
    let session = req.extensions().get::<Session>().unwrap();
    session.destroy();
    "bye"
  });
  router.wrap(SessionMiddleware::new());

  let client = TestClient::new(router);
  client.post("/login").send().await;
  assert!(client.cookie("tako_session").is_some());
  let resp = client.post("/logout").send().await;

  let expired = resp
    .headers()
    .get_all("set-cookie")
    .iter()
    .filter_map(|v| v.to_str().ok())
    .find(|s| s.starts_with("tako_session="))
    .expect("logout response should carry expiring cookie");
  assert!(
    expired.contains("Max-Age=0"),
    "expected Max-Age=0, got: {expired}"
  );
  assert!(
    expired.contains("Expires=Thu, 01 Jan 1970"),
    "expected past Expires, got: {expired}"
  );
}
