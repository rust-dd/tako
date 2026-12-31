use std::sync::Arc;
use std::sync::Mutex;

use super::*;

#[tokio::test]
async fn nest_mounts_child_under_prefix() {
  let mut child = Router::new();
  child.get("/users", |_req: Request| async { "users" });
  child.post("/users", |_req: Request| async { "created" });

  let mut root = Router::new();
  root.nest("/api/v1", child);

  let client = TestClient::new(root);
  let resp = client.get("/api/v1/users").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "users");

  let resp = client.post("/api/v1/users").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "created");

  let resp = client.get("/users").send().await;
  assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn nest_does_not_double_stack_middleware_on_re_nest() {
  let counter = Arc::new(Mutex::new(0u32));
  let counter_mw = counter.clone();

  let mut child = Router::new();
  child.get("/ping", |_req: Request| async { "pong" });
  child.middleware(async move |req, next| {
    let counter = counter_mw.clone();

    *counter.lock().unwrap() += 1;
    next.run(req).await
  });

  let mut root = Router::new();
  // Router is move-only, so a second child of the same shape stands in for nesting one twice.
  let mut child2 = Router::new();
  child2.get("/ping", |_req: Request| async { "pong" });
  let counter_mw2 = counter.clone();
  child2.middleware(async move |req, next| {
    *counter_mw2.lock().unwrap() += 1;
    next.run(req).await
  });

  root.nest("/a", child);
  root.nest("/b", child2);

  let client = TestClient::new(root);
  let _ = client.get("/a/ping").send().await;
  assert_eq!(
    *counter.lock().unwrap(),
    1,
    "middleware fired more than once on /a/ping"
  );
  let _ = client.get("/b/ping").send().await;
  assert_eq!(
    *counter.lock().unwrap(),
    2,
    "middleware fired more than once on /b/ping"
  );
}

#[tokio::test]
async fn with_state_isolates_two_routers_in_same_process() {
  use tako::extractors::state::State;

  async fn echo_state(State(s): State<String>) -> impl tako::responder::Responder {
    (*s).clone()
  }

  let mut router_a = Router::new();
  router_a.with_state::<String>("router-a".to_string());
  router_a.get("/whoami", echo_state);

  let mut router_b = Router::new();
  router_b.with_state::<String>("router-b".to_string());
  router_b.get("/whoami", echo_state);

  let client_a = TestClient::new(router_a);
  let resp_a = client_a.get("/whoami").send().await;
  assert_eq!(resp_a.text().await, "router-a");

  let client_b = TestClient::new(router_b);
  let resp_b = client_b.get("/whoami").send().await;
  assert_eq!(resp_b.text().await, "router-b");
}

#[derive(Clone)]
struct GlobalOnly(&'static str);

async fn read_global(
  tako::extractors::state::State(g): tako::extractors::state::State<GlobalOnly>,
) -> impl tako::responder::Responder {
  g.0
}

#[tokio::test]
async fn state_does_not_read_the_process_global_value() {
  tako::state::get_or_init_state(|| GlobalOnly("global"));

  let mut router = Router::new();
  router.get("/", read_global);

  // `TestClient` refuses a router with missing state.
  let resp = router.dispatch(Request::new(TakoBody::empty())).await;
  assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn scope_groups_routes_under_prefix() {
  let mut router = Router::new();
  router.scope("/api/v1", |r| {
    r.get("/users", |_req: Request| async { "users" });
    r.scope("/admin", |r2| {
      r2.get("/dashboard", |_req: Request| async { "dashboard" });
    });
  });

  let client = TestClient::new(router);
  let resp = client.get("/api/v1/users").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  let resp = client.get("/api/v1/admin/dashboard").send().await;
  assert_eq!(resp.status(), StatusCode::OK);
  assert_eq!(resp.text().await, "dashboard");
}

#[test]
fn routes_returns_every_registered_route() {
  let mut router = Router::new();
  router.route(Method::GET, "/health", |_req: Request| async { "ok" });
  router.route(Method::POST, "/shorten", |_req: Request| async { "ok" });
  router.route(Method::GET, "/{id}", |_req: Request| async { "ok" });

  let mut seen: Vec<(Method, String)> = router
    .routes()
    .iter()
    .map(|r| (r.method.clone(), r.path.to_string()))
    .collect();
  seen.sort_by(|a, b| a.1.cmp(&b.1));

  assert_eq!(
    seen,
    vec![
      (Method::GET, "/health".to_string()),
      (Method::POST, "/shorten".to_string()),
      (Method::GET, "/{id}".to_string()),
    ]
  );
}

#[test]
fn routes_reflect_scope_prefixes() {
  let mut router = Router::new();
  router.scope("/api/v1", |r| {
    r.get("/users", |_req: Request| async { "ok" });
  });

  let paths: Vec<String> = router.routes().iter().map(|r| r.path.to_string()).collect();
  assert_eq!(paths, vec!["/api/v1/users".to_string()]);
}
