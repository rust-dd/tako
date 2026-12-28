use std::sync::atomic::Ordering;
use std::time::Duration;

use tako_rs_core::body::TakoBody;
use tako_rs_core::router::Router;

use super::super::key::BucketKey;
use super::Algorithm;
use super::RateLimiterBuilder;

#[cfg_attr(feature = "compio", compio::test)]
#[cfg_attr(not(feature = "compio"), tokio::test)]
async fn janitor_handles_both_algorithms_and_preserves_active_keys() {
  for algorithm in [Algorithm::TokenBucket, Algorithm::Gcra] {
    for (refill_rate, kept) in [(1_000, false), (1, true)] {
      let plugin = RateLimiterBuilder::new()
        .algorithm(algorithm)
        .max_requests(10)
        .refill_rate(refill_rate)
        .key_fn(|request| Some(request.uri().path().to_owned()))
        .build();
      let mut router = Router::new();
      router.get("/{key}", || async { "ok" });
      router.plugin(plugin.clone());
      router.setup_plugins_once().unwrap();
      let request = http::Request::builder()
        .uri("/key")
        .body(TakoBody::empty())
        .unwrap();
      router.dispatch(request).await;
      assert!(plugin.task_started.load(Ordering::SeqCst));
      std::thread::sleep(Duration::from_millis(5));
      plugin.store.evict().await;
      let key = BucketKey::Custom("/key".into());
      assert_eq!(plugin.store.by_key.contains(&key), kept);
    }
  }
}
