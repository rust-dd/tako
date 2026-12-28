use super::AT_ONCE;
use super::LONG;
use super::SHORT;
use super::alike;
use super::applied;
use super::ask;
use super::expiry;
use super::new_key;
use crate::stores::CsrfTokenStore;

/// Checks a [`CsrfTokenStore`]: a token holds for the session it was issued to, until it expires
/// or its single use is over.
///
/// Panics at the first promise the store breaks, or if an operation fails.
pub async fn csrf_token_store(store: &(impl CsrfTokenStore + ?Sized)) {
  let session = new_key();
  let valid = async |session: &str, token: &str, single_use| {
    ask("validate", store.validate(session, token, single_use)).await
  };
  assert!(
    !valid(&session, "", false).await,
    "a session without a token has none"
  );
  let token = ask("issue", store.issue(&session, LONG)).await;
  assert!(!token.is_empty(), "`issue` returned an empty token");
  for _ in 0..2 {
    assert!(
      valid(&session, &token, false).await,
      "an issued token must be valid"
    );
  }
  for wrong in ["", &token[1..], &format!("{token}0"), &new_key()] {
    assert!(
      !valid(&session, wrong, true).await,
      "a wrong token was valid"
    );
  }
  assert!(
    !valid(&new_key(), &token, true).await,
    "a token was valid in another session"
  );
  assert!(
    valid(&session, &token, true).await,
    "wrong tokens must not use up the right one"
  );
  for single_use in [true, false] {
    let used = valid(&session, &token, single_use).await;
    assert!(!used, "a token was valid after its single use");
  }

  let mut tokens = Vec::new();
  for session in alike(&session) {
    let token = ask("issue", store.issue(&session, LONG)).await;
    tokens.push((session, token));
  }
  for (session, token) in &tokens {
    assert!(
      valid(session, token, false).await,
      "a session lost its token to another"
    );
    let others = tokens.iter().filter(|(_, other)| other == token).count();
    assert_eq!(others, 1, "two sessions got the same token");
  }

  let session = new_key();
  let token = ask("issue", store.issue(&session, LONG)).await;
  let uses = (0..AT_ONCE).map(|_| store.validate(&session, &token, true));
  let won = applied("validate", uses).await;
  assert_eq!(
    won.len(),
    1,
    "of single uses at the same time, one must be valid"
  );

  let [short, long] = [new_key(), new_key()];
  let expired = ask("issue", store.issue(&short, SHORT)).await;
  let kept = ask("issue", store.issue(&long, LONG)).await;
  expiry().await;
  assert!(
    !valid(&short, &expired, false).await,
    "a token was valid after it expired"
  );
  ask("sweep", store.sweep()).await;
  assert!(
    valid(&long, &kept, false).await,
    "`sweep` must leave tokens that are valid"
  );
}
