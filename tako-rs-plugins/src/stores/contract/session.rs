use futures_util::future::join;

use super::AT_ONCE;
use super::LONG;
use super::SHORT;
use super::alike;
use super::applied;
use super::ask;
use super::expiry;
use super::new_key;
use crate::stores::SessionStore;
use crate::stores::StoredSession;

/// Checks a [`SessionStore`]: every write names the current version, applies in one step or not
/// at all, and gives a version the session never had; what has expired is gone.
///
/// Panics at the first promise the store breaks, or if an operation fails.
pub async fn session_store(store: &(impl SessionStore + ?Sized)) {
  writes(store).await;
  rotation(store).await;
  races(store).await;
  lifetimes(store).await;
}

async fn created(store: &(impl SessionStore + ?Sized), id: &str, data: &[u8]) -> StoredSession {
  let done = ask("create", store.create(id, data.to_vec(), LONG)).await;
  assert!(done, "`create` must store a session under an unused id");
  live(store, id).await
}

async fn live(store: &(impl SessionStore + ?Sized), id: &str) -> StoredSession {
  let session = ask("load", store.load(id)).await;
  session.expect("`load` must return a live session")
}

async fn assert_gone(store: &(impl SessionStore + ?Sized), id: &str, why: &str) {
  let session = ask("load", store.load(id)).await;
  assert!(session.is_none(), "`load` returned a session {why}");
}

async fn assert_unchanged(
  store: &(impl SessionStore + ?Sized),
  id: &str,
  before: &StoredSession,
  why: &str,
) {
  let now = live(store, id).await;
  let same = now.data == before.data && now.version == before.version;
  assert!(same, "the session changed {why}");
}

/// Every write that names a session and `version` must be refused.
async fn assert_refused(store: &(impl SessionStore + ?Sized), id: &str, version: &str, why: &str) {
  let (data, new_id) = (|| b"refused".to_vec(), new_key());
  let update = ask("update", store.update(id, version, data(), LONG)).await;
  assert!(!update, "`update` applied {why}");
  let touch = ask("touch", store.touch(id, version, LONG)).await;
  assert!(!touch, "`touch` applied {why}");
  let rotate = ask("rotate", store.rotate(id, version, &new_id, data(), LONG)).await;
  assert!(!rotate, "`rotate` applied {why}");
  assert_gone(store, &new_id, "under the new id of a refused `rotate`").await;
  let remove = ask("remove", store.remove(id, version)).await;
  assert!(!remove, "`remove` applied {why}");
}

async fn writes(store: &(impl SessionStore + ?Sized)) {
  let id = new_key();
  assert_gone(store, &id, "that nobody created").await;
  assert_refused(store, &id, "1", "to a session that does not exist").await;
  assert_gone(store, &id, "after refused writes to an unused id").await;

  let bytes = (0..=u8::MAX).collect::<Vec<_>>();
  let first = created(store, &id, &bytes).await;
  assert!(first.data == bytes, "the data must come back byte for byte");
  let again = ask("create", store.create(&id, Vec::new(), LONG)).await;
  assert!(!again, "`create` must not replace a live session");
  assert_unchanged(store, &id, &first, "after a refused `create`").await;

  let touch = ask("touch", store.touch(&id, &first.version, LONG)).await;
  assert!(touch, "`touch` must apply to the current version");
  assert_unchanged(store, &id, &first, "after `touch`").await;

  let update = store.update(&id, &first.version, Vec::new(), LONG);
  let done = ask("update", update).await;
  assert!(done, "`update` must apply to the current version");
  let second = live(store, &id).await;
  assert!(second.data.is_empty(), "`update` must replace the data");
  assert_ne!(second.version, first.version, "`update` kept the version");
  assert_refused(store, &id, &first.version, "to an old version").await;
  assert_unchanged(store, &id, &second, "after refused writes").await;

  ask("sweep", store.sweep()).await;
  assert_unchanged(store, &id, &second, "after `sweep`").await;
  let done = ask("remove", store.remove(&id, &second.version)).await;
  assert!(done, "`remove` must apply to the current version");
  assert_gone(store, &id, "after `remove`").await;
  let third = created(store, &id, b"new").await;
  let used = [&first.version, &second.version].contains(&&third.version);
  assert!(
    !used,
    "a session created again got a version its id had before"
  );

  let ids = alike(&id);
  for id in &ids {
    created(store, id, id.as_bytes()).await;
  }
  for id in &ids {
    let session = live(store, id).await;
    assert!(session.data == id.as_bytes(), "two ids share one session");
  }
}

async fn rotation(store: &(impl SessionStore + ?Sized)) {
  let [from, to, taken] = [new_key(), new_key(), new_key()];
  let before = created(store, &from, b"before").await;
  let other = created(store, &taken, b"other").await;
  let (data, version) = (|| b"after".to_vec(), &before.version);

  let done = ask("rotate", store.rotate(&from, version, &taken, data(), LONG)).await;
  assert!(!done, "`rotate` must not take the id of a live session");
  assert_unchanged(store, &taken, &other, "when another was rotated to its id").await;
  assert_unchanged(store, &from, &before, "after a refused `rotate`").await;

  let done = ask("rotate", store.rotate(&from, version, &to, data(), LONG)).await;
  assert!(done, "`rotate` must apply to the current version");
  assert_gone(store, &from, "under the old id after `rotate`").await;
  let after = live(store, &to).await;
  assert!(after.data == data(), "`rotate` must store the new data");
  assert_refused(store, &from, version, "to an id that was rotated away").await;
  assert_unchanged(store, &to, &after, "after writes to its old id").await;
}

async fn races(store: &(impl SessionStore + ?Sized)) {
  let numbers = || (0..AT_ONCE as u8).map(|number| vec![number]);
  let id = new_key();
  let creates = numbers().map(|data| store.create(&id, data, LONG));
  let won = applied("create", creates).await;
  assert_eq!(won.len(), 1, "of creates at the same time, one must apply");
  let session = live(store, &id).await;
  assert!(
    session.data == [won[0] as u8],
    "the data is another create's"
  );

  let updates = numbers().map(|data| store.update(&id, &session.version, data, LONG));
  let won = applied("update", updates).await;
  assert_eq!(won.len(), 1, "of updates of one version, one must apply");
  let session = live(store, &id).await;
  assert!(
    session.data == [won[0] as u8],
    "the data is another update's"
  );

  let ids = numbers().map(|_| new_key()).collect::<Vec<_>>();
  let rotations = (ids.iter()).map(|to| store.rotate(&id, &session.version, to, vec![1], LONG));
  let won = applied("rotate", rotations).await;
  assert_eq!(won.len(), 1, "of rotations of one version, one must apply");
  assert_gone(store, &id, "under the old id after `rotate`").await;
  for (index, id) in ids.iter().enumerate() {
    if won[0] == index {
      live(store, id).await;
    } else {
      assert_gone(store, id, "under the new id of a refused `rotate`").await;
    }
  }

  for _ in 0..AT_ONCE {
    let [id, to] = [new_key(), new_key()];
    let version = &created(store, &id, b"").await.version;
    let update = ask("update", store.update(&id, version, vec![1], LONG));
    let rotate = ask("rotate", store.rotate(&id, version, &to, vec![2], LONG));
    let (updated, rotated) = join(update, rotate).await;
    assert!(
      updated != rotated,
      "an update and a rotation of one version: one must apply"
    );
    let (kept, gone) = if updated { (&id, &to) } else { (&to, &id) };
    live(store, kept).await;
    assert_gone(store, gone, "under both ids of a rotation").await;

    let version = &live(store, kept).await.version;
    let update = ask("update", store.update(kept, version, vec![1], LONG));
    let remove = ask("remove", store.remove(kept, version));
    let (updated, removed) = join(update, remove).await;
    assert!(
      updated != removed,
      "an update and a removal of one version: one must apply"
    );
    if removed {
      assert_gone(store, kept, "that an update brought back after `remove`").await;
    }
  }
}

async fn lifetimes(store: &(impl SessionStore + ?Sized)) {
  let [expires, touched, updated, shortened, rotated, new_id] = std::array::from_fn(|_| new_key());
  for id in [&expires, &touched, &updated, &rotated] {
    let done = ask("create", store.create(id, vec![1], SHORT)).await;
    assert!(done, "`create` must store a session under an unused id");
  }
  let version = |id| async move { live(store, id).await.version };
  let old = version(&expires).await;
  let long = version(&touched).await;
  assert!(ask("touch", store.touch(&touched, &long, LONG)).await);
  let long = version(&updated).await;
  assert!(ask("update", store.update(&updated, &long, vec![2], LONG)).await);
  let long = version(&rotated).await;
  assert!(
    ask(
      "rotate",
      store.rotate(&rotated, &long, &new_id, vec![2], LONG)
    )
    .await
  );
  let short = created(store, &shortened, b"").await.version;
  assert!(ask("touch", store.touch(&shortened, &short, SHORT)).await);
  expiry().await;

  assert_gone(store, &expires, "whose lifetime was over").await;
  assert_gone(store, &shortened, "whose lifetime `touch` had shortened").await;
  assert_refused(store, &expires, &old, "to an expired session").await;
  assert_gone(store, &expires, "after refused writes to an expired one").await;
  for (id, operation) in [
    (&touched, "touch"),
    (&updated, "update"),
    (&new_id, "rotate"),
  ] {
    let session = ask("load", store.load(id)).await;
    assert!(session.is_some(), "`{operation}` must restart the lifetime");
  }
  let again = created(store, &expires, b"").await;
  assert_ne!(
    again.version, old,
    "an id got a version it had before it expired"
  );
  ask("sweep", store.sweep()).await;
  assert_unchanged(store, &expires, &again, "after `sweep`").await;
}
