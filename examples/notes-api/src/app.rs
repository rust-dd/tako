use std::time::Duration;

use tako::middleware::request_id::RequestId;
use tako::middleware::security_headers::SecurityHeaders;
use tako::middleware::session::SessionMiddleware;
use tako::router::Router;

use crate::account;
use crate::account::Accounts;
use crate::note;
use crate::note::Notes;

/// Everything but the listener, so that a test can use the same router.
pub fn router() -> Router {
  let mut router = Router::new();
  router.with_state(Accounts::demo());
  router.with_state(Notes::default());

  router.wrap(RequestId::new());
  router.wrap(SecurityHeaders::new());
  router.wrap(SessionMiddleware::new());
  router.timeout(Duration::from_secs(10));
  router.use_problem_json();

  router.merge(account::router());
  router.nest("/notes", note::router());
  router
}
