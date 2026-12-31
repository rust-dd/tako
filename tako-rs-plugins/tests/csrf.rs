use http::Method;
use http::StatusCode;
use http::header;
use tako_rs_core::body::TakoBody;
use tako_rs_core::router::Router;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;
use tako_rs_plugins::middleware::csrf::Csrf;
use tako_rs_plugins::middleware::session::Session;
use tako_rs_plugins::middleware::session::SessionMiddleware;
use tako_rs_plugins::stores::memory::MemoryCsrfTokenStore;

fn csrf(stored: bool) -> Csrf {
  if stored {
    Csrf::new().store(MemoryCsrfTokenStore::new())
  } else {
    Csrf::new()
  }
}

fn request(method: Method, path: &str, cookies: &str, token: &str) -> Request {
  http::Request::builder()
    .method(method)
    .uri(path)
    .header(header::COOKIE, cookies)
    .header("x-csrf-token", token)
    .body(TakoBody::empty())
    .unwrap()
}

fn cookies(response: &Response) -> String {
  response
    .headers()
    .get_all(header::SET_COOKIE)
    .iter()
    .map(|value| value.to_str().unwrap().split(';').next().unwrap())
    .collect::<Vec<_>>()
    .join("; ")
}

fn token(response: &Response) -> &str {
  response
    .headers()
    .get_all(header::SET_COOKIE)
    .iter()
    .filter_map(|value| value.to_str().unwrap().strip_prefix("csrf_token="))
    .map(|value| value.split(';').next().unwrap())
    .next()
    .unwrap()
}

#[cfg_attr(feature = "compio", compio::test)]
#[cfg_attr(not(feature = "compio"), tokio::test)]
async fn session_rotation_replaces_the_token_and_preserves_unrelated_cookies() {
  for stored in [false, true] {
    for method in [Method::GET, Method::POST] {
      let mut router = Router::new();
      router.wrap(SessionMiddleware::new());
      router.wrap(csrf(stored));
      router.get("/", || async { "ready" });
      router.route(method.clone(), "/rotate", |request: Request| async move {
        request.extensions().get::<Session>().unwrap().rotate();
        http::Response::builder()
          .header(header::SET_COOKIE, "theme=dark; Path=/")
          .body(TakoBody::empty())
          .unwrap()
      });
      let initial = router.dispatch(request(Method::GET, "/", "", "")).await;
      let response = router
        .dispatch(request(
          method,
          "/rotate",
          &cookies(&initial),
          token(&initial),
        ))
        .await;

      assert_eq!(response.status(), StatusCode::OK);
      assert!(cookies(&response).contains("theme=dark"));
      assert_ne!(token(&response), token(&initial));
    }
  }
}

async fn assert_exempt_boundaries(stored: bool) {
  for exemption in ["/webhook", "/webhook/"] {
    let mut router = Router::new();
    router.wrap(SessionMiddleware::new());
    router.wrap(csrf(stored).exempt(exemption));
    for path in [
      "/webhook",
      "/webhook/events",
      "/webhooks-admin",
      "/webhook-admin",
      "/other",
    ] {
      router.post(path, || async { StatusCode::ACCEPTED });
    }
    for path in ["/webhooks-admin", "/webhook-admin", "/other"] {
      let response = router.dispatch(request(Method::POST, path, "", "")).await;
      assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "{exemption}: {path}"
      );
    }
    for path in ["/webhook", "/webhook/events"] {
      let response = router.dispatch(request(Method::POST, path, "", "")).await;
      assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "{exemption}: {path}"
      );
    }
  }
}

#[cfg_attr(feature = "compio", compio::test)]
#[cfg_attr(not(feature = "compio"), tokio::test)]
async fn session_bound_exemptions_only_match_complete_path_segments() {
  assert_exempt_boundaries(false).await;
}

#[cfg_attr(feature = "compio", compio::test)]
#[cfg_attr(not(feature = "compio"), tokio::test)]
async fn stored_token_exemptions_only_match_complete_path_segments() {
  assert_exempt_boundaries(true).await;
}
