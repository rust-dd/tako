use std::collections::HashMap;
use std::sync::Arc;

use argon2::Argon2;
use argon2::PasswordHasher;
use argon2::PasswordVerifier;
use argon2::password_hash::phc::PasswordHash;
use http::request::Parts;
use serde::Deserialize;
use tako::StatusCode;
use tako::extractors::FromRequestParts;
use tako::extractors::extension::Extension;
use tako::extractors::json::Json;
use tako::extractors::state::State;
use tako::middleware::session::Session;
use tako::plugins::rate_limiter::RateLimiterBuilder;
use tako::problem::Problem;
use tako::router::Router;

/// Password hashes by user name; a database in a real service.
#[derive(Clone)]
pub struct Accounts(Arc<HashMap<String, String>>);

impl Accounts {
  pub fn demo() -> Self {
    let account = |name: &str, password: &str| {
      let hash = Argon2::default().hash_password(password.as_bytes());
      (
        name.to_owned(),
        hash.expect("a password to hash").to_string(),
      )
    };
    Self(Arc::new(HashMap::from([
      account("ada", "engine"),
      account("grace", "compiler"),
    ])))
  }

  /// Slow on purpose, as a password hash has to be.
  fn verify(&self, name: &str, password: &str) -> bool {
    // An unknown name costs as much as a wrong password, or the time would tell them apart.
    let hash = self.0.get(name).or_else(|| self.0.values().next());
    let hash = hash.and_then(|hash| PasswordHash::new(hash).ok());
    let matches = hash.is_some_and(|hash| {
      let argon2 = Argon2::default();
      argon2.verify_password(password.as_bytes(), &hash).is_ok()
    });
    matches && self.0.contains_key(name)
  }
}

/// Who is signed in. A handler that takes one answers 401 to everyone else.
pub struct User(pub String);

const USER: &str = "user";

/// The name in the request's session.
pub fn signed_in(session: &Session) -> Option<String> {
  session.get::<String>(USER)
}

impl<'a> FromRequestParts<'a> for User {
  type Error = Problem;

  async fn from_request_parts(parts: &'a mut Parts) -> Result<Self, Self::Error> {
    let session = parts.extensions.get::<Session>();
    session.and_then(signed_in).map(Self).ok_or_else(|| {
      Problem::from_status(StatusCode::UNAUTHORIZED).with_detail("sign in at /login first")
    })
  }
}

#[derive(Deserialize)]
struct Credentials {
  name: String,
  password: String,
}

async fn login(
  State(accounts): State<Accounts>,
  Extension(session): Extension<Session>,
  Json(credentials): Json<Credentials>,
) -> Result<StatusCode, Problem> {
  let Credentials { name, password } = credentials;
  let accounts = accounts.clone();
  // On the worker's own thread, the hash would hold up its other connections.
  let checked = tokio::task::spawn_blocking(move || {
    let known = accounts.verify(&name, &password);
    known.then_some(name)
  });
  match checked.await {
    Ok(Some(name)) => {
      // A new id, so that one planted before the login is worth nothing.
      session.rotate();
      session.set(USER, name);
      Ok(StatusCode::NO_CONTENT)
    }
    Ok(None) => {
      Err(Problem::from_status(StatusCode::UNAUTHORIZED).with_detail("wrong name or password"))
    }
    Err(_) => Err(Problem::from_status(StatusCode::INTERNAL_SERVER_ERROR)),
  }
}

async fn logout(Extension(session): Extension<Session>) -> StatusCode {
  session.destroy();
  StatusCode::NO_CONTENT
}

pub fn router() -> Router {
  let mut router = Router::new();
  let guesses = RateLimiterBuilder::new().requests_per_minute(10).build();
  router.post("/login", login).plugin(guesses);
  router.post("/logout", logout);
  router
}
