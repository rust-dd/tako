//! Rewrites non-JSON 4xx/5xx responses of the routes it wraps into RFC 9457 problem documents;
//! [`use_problem_json`](tako_rs_core::router::Router::use_problem_json) does so for a whole router.

use tako_rs_core::extractors::Entries;
use tako_rs_core::middleware::After;
use tako_rs_core::middleware::Hook;
use tako_rs_core::problem::default_problem_responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

pub struct ProblemJson {
  client_errors: bool,
  server_errors: bool,
}

impl Default for ProblemJson {
  fn default() -> Self {
    Self::new()
  }
}

impl ProblemJson {
  /// Converts both 4xx and 5xx responses.
  pub fn new() -> Self {
    Self {
      client_errors: true,
      server_errors: true,
    }
  }

  pub fn client_errors(mut self, on: bool) -> Self {
    self.client_errors = on;
    self
  }

  pub fn server_errors(mut self, on: bool) -> Self {
    self.server_errors = on;
    self
  }
}

impl<M: Mode> Hook<M> for ProblemJson {
  type Carry = ();

  const ENTRIES: Entries = Entries::NONE;

  fn before(&self, _: &mut Request) -> Result<(), Response> {
    Ok(())
  }

  fn after(&self, (): (), response: Response) -> After<M> {
    let status = response.status();
    let convert = (self.client_errors && status.is_client_error())
      || (self.server_errors && status.is_server_error());
    After::Ready(if convert {
      default_problem_responder(response)
    } else {
      response
    })
  }
}

install_hook!(ProblemJson);
