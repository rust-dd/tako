//! Validates JSON request or response bodies against a schema compiled once; violations become
//! `application/problem+json`. Bodies are buffered, so mount it only where needed.

use std::future::Future;
use std::sync::Arc;

use http::HeaderValue;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use http_body_util::BodyExt;
use jsonschema::Validator;
use serde_json::Value;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::body::buffer_body;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::responder::Responder;
use tako_rs_core::router::Mode;
use tako_rs_core::types::Request;
use tako_rs_core::types::Response;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ValidateTarget {
  Request,
  Response,
}

pub struct JsonSchema {
  validator: Arc<Validator>,
  target: ValidateTarget,
  max_bytes: usize,
}

// Cold startup constructors; boxing the error would only burden callers.
#[allow(clippy::result_large_err)]
impl JsonSchema {
  /// Invalid or non-conforming JSON bodies get 400 before the handler runs.
  pub fn for_request(schema: Value) -> Result<Self, jsonschema::ValidationError<'static>> {
    Self::new(schema, ValidateTarget::Request)
  }

  /// Non-conforming JSON responses become 500; unparsable ones pass through unchanged.
  pub fn for_response(schema: Value) -> Result<Self, jsonschema::ValidationError<'static>> {
    Self::new(schema, ValidateTarget::Response)
  }

  fn new(
    schema: Value,
    target: ValidateTarget,
  ) -> Result<Self, jsonschema::ValidationError<'static>> {
    let validator = jsonschema::validator_for(&schema)?;
    Ok(Self {
      validator: Arc::new(validator),
      target,
      max_bytes: 1024 * 1024,
    })
  }

  /// Defaults to 1 MiB; larger requests get 413 and larger responses become 500.
  pub fn max_bytes(mut self, n: usize) -> Self {
    self.max_bytes = n;
    self
  }
}

fn is_json(content_type: Option<&HeaderValue>) -> bool {
  content_type
    .and_then(|v| v.to_str().ok())
    .map(str::to_ascii_lowercase)
    .is_some_and(|s| s.contains("json"))
}

fn problem(status: StatusCode, errors: &[String]) -> Response {
  let body = serde_json::json!({
    "type": "about:blank",
    "title": status.canonical_reason().unwrap_or("Bad Request"),
    "status": status.as_u16(),
    "errors": errors,
  });
  let mut resp = http::Response::builder()
    .status(status)
    .body(TakoBody::from(
      serde_json::to_vec(&body).unwrap_or_default(),
    ))
    .expect("valid problem response");
  resp.headers_mut().insert(
    CONTENT_TYPE,
    HeaderValue::from_static("application/problem+json"),
  );
  resp
}

impl<M: Mode> Middleware<M> for JsonSchema {
  fn call(&self, mut req: Request, next: Next<M>) -> impl Future<Output = Response> + 'static {
    let validator = self.validator.clone();
    let target = self.target;
    let max_bytes = self.max_bytes;
    async move {
      match target {
        ValidateTarget::Request => {
          if !is_json(req.headers().get(CONTENT_TYPE)) {
            return next.run(req).await;
          }
          let collected = match buffer_body(&mut req, Some(max_bytes)).await {
            Ok(body) => body,
            Err(error) => return error.into_response(),
          };
          match serde_json::from_slice::<Value>(&collected) {
            Ok(value) => {
              let errors: Vec<String> = validator
                .iter_errors(&value)
                .map(|e| e.to_string())
                .collect();
              if !errors.is_empty() {
                return problem(StatusCode::BAD_REQUEST, &errors);
              }
              drop(collected);
              next.run(req).await
            }
            Err(e) => problem(StatusCode::BAD_REQUEST, &[e.to_string()]),
          }
        }
        ValidateTarget::Response => {
          let resp = next.run(req).await;
          if !is_json(resp.headers().get(CONTENT_TYPE)) {
            return resp;
          }
          let (parts, body) = resp.into_parts();
          let limited = http_body_util::Limited::new(body, max_bytes);
          let Ok(collected) = limited.collect().await else {
            // Partially consumed, so the original body cannot be replayed.
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
          };
          let trailers = collected.trailers().cloned();
          let bytes = collected.to_bytes();
          if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            let errors = validator
              .iter_errors(&value)
              .map(|e| e.to_string())
              .collect::<Vec<_>>();
            if !errors.is_empty() {
              return problem(StatusCode::INTERNAL_SERVER_ERROR, &errors);
            }
          }
          let body = match trailers {
            Some(trailers) => TakoBody::with_trailers(bytes, trailers),
            None => TakoBody::from(bytes),
          };
          http::Response::from_parts(parts, body)
        }
      }
    }
  }
}
