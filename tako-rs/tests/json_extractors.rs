#![cfg(feature = "simd")]

use http::Method;
use serde::Deserialize;
use serde::Serialize;
use tako::body::TakoBody;
use tako::extractors::FromRequest;
use tako::extractors::json::Json;
use tako::extractors::json::SimdJsonMode;
use tako::extractors::simdjson::SimdJson;
use tako::extractors::simdjson::SonicJson;

#[derive(Debug, Deserialize, Serialize, PartialEq)]
struct Payload {
  name: String,
  age: u32,
  tags: Vec<String>,
}

fn sample_payload() -> &'static str {
  r#"{"name":"Alice","age":30,"tags":["a","b","c"]}"#
}

fn expected() -> Payload {
  Payload {
    name: "Alice".to_string(),
    age: 30,
    tags: vec!["a".to_string(), "b".to_string(), "c".to_string()],
  }
}

fn json_request(body: &'static str) -> http::Request<TakoBody> {
  http::Request::builder()
    .method(Method::POST)
    .uri("/api")
    .header("content-type", "application/json")
    .body(TakoBody::from(body))
    .unwrap()
}

#[tokio::test]
async fn every_json_extractor_reads_the_same_payload() {
  for mode in [
    SimdJsonMode::Always,
    SimdJsonMode::Threshold(usize::MAX),
    SimdJsonMode::Never,
  ] {
    let mut req = json_request(sample_payload());
    req.extensions_mut().insert(mode);
    let Json(payload) = Json::<Payload>::from_request(&mut req).await.unwrap();
    assert_eq!(payload, expected());
  }

  let mut req = json_request(sample_payload());
  let SimdJson(payload) = SimdJson::<Payload>::from_request(&mut req).await.unwrap();
  assert_eq!(payload, expected());

  let mut req = json_request(sample_payload());
  let SonicJson(payload) = SonicJson::<Payload>::from_request(&mut req).await.unwrap();
  assert_eq!(payload, expected());
}
