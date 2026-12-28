use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use http::HeaderValue;
use http::header::LOCATION;
use serde::Deserialize;
use serde::Serialize;
use tako::StatusCode;
use tako::extractors::json::Json;
use tako::extractors::params::Params;
use tako::extractors::query::Query;
use tako::extractors::state::State;
use tako::extractors::validate::Validated;
use tako::middleware::session::Session;
use tako::plugins::idempotency::IdempotencyBuilder;
use tako::plugins::idempotency::IdempotencyIdentity;
use tako::problem::Problem;
use tako::responder::Responder;
use tako::router::Router;
use validator::Validate;

use crate::account::User;
use crate::account::signed_in;

#[derive(Clone, Serialize)]
struct Note {
  id: u64,
  title: String,
  text: String,
}

#[derive(Deserialize, Validate)]
struct Draft {
  #[validate(length(min = 1, max = 100))]
  title: String,
  #[validate(length(max = 10_000))]
  #[serde(default)]
  text: String,
}

/// Each note under its owner and id; a database in a real service.
#[derive(Clone, Default)]
pub struct Notes(Arc<Mutex<Stored>>);

#[derive(Default)]
struct Stored {
  last: u64,
  notes: BTreeMap<(String, u64), Note>,
}

impl Notes {
  fn lock(&self) -> MutexGuard<'_, Stored> {
    self.0.lock().unwrap_or_else(PoisonError::into_inner)
  }
}

fn missing() -> Problem {
  Problem::from_status(StatusCode::NOT_FOUND).with_detail("you have no note with this id")
}

#[derive(Deserialize)]
#[serde(default)]
struct Page {
  after: u64,
  limit: usize,
}

impl Default for Page {
  fn default() -> Self {
    Self {
      after: 0,
      limit: 20,
    }
  }
}

async fn list(user: User, State(notes): State<Notes>, Query(page): Query<Page>) -> impl Responder {
  let stored = notes.lock();
  let from = (user.0.clone(), page.after.saturating_add(1));
  let own = stored.notes.range(from..=(user.0, u64::MAX));
  let own = own.map(|(_, note)| note.clone());
  Json(own.take(page.limit.min(100)).collect::<Vec<_>>())
}

async fn create(
  user: User,
  State(notes): State<Notes>,
  Validated(Json(draft)): Validated<Json<Draft>>,
) -> impl Responder {
  let mut stored = notes.lock();
  stored.last += 1;
  let note = Note {
    id: stored.last,
    title: draft.title,
    text: draft.text,
  };
  stored.notes.insert((user.0, note.id), note.clone());
  let location = HeaderValue::try_from(format!("/notes/{}", note.id)).expect("digits");
  (StatusCode::CREATED, [(LOCATION, location)], Json(note))
}

async fn show(
  user: User,
  State(notes): State<Notes>,
  Params(id): Params<u64>,
) -> Result<impl Responder, Problem> {
  let note = notes.lock().notes.get(&(user.0, id)).cloned();
  note.map(Json).ok_or_else(missing)
}

async fn replace(
  user: User,
  State(notes): State<Notes>,
  Params(id): Params<u64>,
  Validated(Json(draft)): Validated<Json<Draft>>,
) -> Result<impl Responder, Problem> {
  let mut stored = notes.lock();
  let note = stored.notes.get_mut(&(user.0, id)).ok_or_else(missing)?;
  note.title = draft.title;
  note.text = draft.text;
  Ok(Json(note.clone()))
}

async fn remove(
  user: User,
  State(notes): State<Notes>,
  Params(id): Params<u64>,
) -> Result<StatusCode, Problem> {
  let removed = notes.lock().notes.remove(&(user.0, id));
  removed.map(|_| StatusCode::NO_CONTENT).ok_or_else(missing)
}

pub fn router() -> Router {
  let mut router = Router::new();
  router.get("/", list);
  router.post("/", create);
  router.get("/{id}", show);
  router.put("/{id}", replace);
  router.delete("/{id}", remove);
  // A client that got no answer sends its note again with the same `Idempotency-Key`.
  router.plugin(
    IdempotencyBuilder::new()
      .identity_fn(|request| {
        let session = request.extensions().get::<Session>()?;
        signed_in(session).map(IdempotencyIdentity::new)
      })
      .build(),
  );
  router
}
