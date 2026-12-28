//! Loads a request's session and stores what the request did to it.

use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use super::cookie::generate_session_id;
use super::data::Session;
use super::store::SessionRecord;
use super::store::SessionTtl;
use super::store::Values;
use crate::stores::SessionStore;
use crate::stores::StoreResult;

/// How often a write is repeated on data other requests stored meanwhile.
const ATTEMPTS: usize = 32;

/// A live session as this request read it.
pub(super) struct Loaded {
  id: String,
  version: String,
  created_at: u64,
  /// The stored record, read again only after a conflict.
  record: Vec<u8>,
}

pub(super) enum Saved {
  /// The session is stored under `id` for `max_age` seconds.
  As { id: String, max_age: u64 },
  /// Nothing to store, or another request changed or ended the session, so its cookies stand.
  Skipped,
  /// Changes of this request could not be stored.
  Refused,
}

/// The live session `id` and its data; one past its absolute lifetime is removed.
pub(super) async fn load<S: SessionStore>(
  store: &S,
  ttl: &SessionTtl,
  id: &str,
) -> StoreResult<Option<(Loaded, Values)>> {
  let Some(stored) = store.load(id).await? else {
    return Ok(None);
  };
  let SessionRecord { data, created_at } =
    serde_json::from_slice::<SessionRecord<Values>>(&stored.data)?;
  let age = unix_secs()?.saturating_sub(created_at);
  if ttl.absolute_secs.is_some_and(|cap| age >= cap) {
    store.remove(id, &stored.version).await?;
    return Ok(None);
  }
  let loaded = Loaded {
    id: id.to_owned(),
    version: stored.version,
    created_at,
    record: stored.data,
  };
  Ok(Some((loaded, data)))
}

/// Stores the changes `session` holds. A session nobody wrote to is not created, and one that
/// was only read keeps its data and version.
pub(super) async fn save<S: SessionStore>(
  store: &S,
  ttl: &SessionTtl,
  session: &Session,
  loaded: Option<Loaded>,
) -> StoreResult<Saved> {
  let Some(mut loaded) = loaded else {
    return create(store, ttl, session).await;
  };
  let rotate = session.rotation_requested();
  if !rotate && !session.is_changed() {
    let max_age = max_age(ttl, loaded.created_at)?;
    let kept = store
      .touch(&loaded.id, &loaded.version, Duration::from_secs(max_age))
      .await
      .unwrap_or_else(|error| {
        // The request read what it needed; the session only ends earlier than its cookie says.
        tracing::warn!(%error, "a session's lifetime could not be extended");
        true
      });
    return Ok(if kept {
      Saved::As {
        id: loaded.id,
        max_age,
      }
    } else {
      Saved::Skipped
    });
  }
  for _ in 0..ATTEMPTS {
    let max_age = max_age(ttl, loaded.created_at)?;
    let lifetime = Duration::from_secs(max_age);
    let data = session.to_record(loaded.created_at)?;
    let Loaded { id, version, .. } = &loaded;
    let new_id = rotate.then(generate_session_id);
    let stored = match &new_id {
      Some(new_id) => store.rotate(id, version, new_id, data, lifetime).await?,
      None => store.update(id, version, data, lifetime).await?,
    };
    if stored {
      let id = new_id.unwrap_or(loaded.id);
      return Ok(Saved::As { id, max_age });
    }
    let Some((current, values)) = load(store, ttl, id).await? else {
      // Rotated, destroyed, revoked or expired; writing it again would bring it back.
      return Ok(if session.must_be_stored() {
        Saved::Refused
      } else {
        Saved::Skipped
      });
    };
    let base = serde_json::from_slice::<SessionRecord<Values>>(&loaded.record)?;
    if !session.rebase(&base.data, values) {
      return Ok(Saved::Refused);
    }
    loaded = current;
  }
  Ok(Saved::Refused)
}

async fn create<S: SessionStore>(
  store: &S,
  ttl: &SessionTtl,
  session: &Session,
) -> StoreResult<Saved> {
  if !session.is_changed() {
    return Ok(Saved::Skipped);
  }
  let created_at = unix_secs()?;
  let max_age = max_age(ttl, created_at)?;
  let id = generate_session_id();
  let data = session.to_record(created_at)?;
  if !store
    .create(&id, data, Duration::from_secs(max_age))
    .await?
  {
    return Err(std::io::Error::other("session id collision").into());
  }
  Ok(Saved::As { id, max_age })
}

/// Removes the session, whatever other requests write to it meanwhile.
pub(super) async fn remove<S: SessionStore>(store: &S, loaded: Loaded) -> StoreResult<()> {
  let Loaded {
    id, mut version, ..
  } = loaded;
  for _ in 0..ATTEMPTS {
    if store.remove(&id, &version).await? {
      return Ok(());
    }
    match store.load(&id).await? {
      Some(current) => version = current.version,
      None => return Ok(()),
    }
  }
  Err(std::io::Error::other("other requests kept changing a session being removed").into())
}

/// Seconds a session has left without another request.
fn max_age(ttl: &SessionTtl, created_at: u64) -> StoreResult<u64> {
  let Some(cap) = ttl.absolute_secs else {
    return Ok(ttl.idle_secs);
  };
  let age = unix_secs()?.saturating_sub(created_at);
  Ok(cap.saturating_sub(age).min(ttl.idle_secs))
}

fn unix_secs() -> StoreResult<u64> {
  Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}
