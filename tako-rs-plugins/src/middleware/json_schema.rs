//! Validates JSON request or response bodies against a schema compiled once; a request that breaks
//! it gets `application/problem+json`. Bodies are buffered, so mount it only where needed.

use std::sync::Arc;

use http::HeaderValue;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use http_body_util::BodyExt;
use jsonschema::ValidationError;
use jsonschema::Validator;
use serde_json::Value;
use tako_rs_core::body::TakoBody;
use tako_rs_core::extractors::body::buffer_body;
use tako_rs_core::middleware::Middleware;
use tako_rs_core::middleware::Next;
use tako_rs_core::problem::Problem;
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
  /// Invalid or non-conforming JSON bodies get 400 before the handler runs. The answer lists up
  /// to 32 violations, or only the first one when the body is over 64 KiB.
  pub fn for_request(schema: Value) -> Result<Self, ValidationError<'static>> {
    Self::new(schema, ValidateTarget::Request)
  }

  /// Non-conforming JSON responses are logged and become a 500 without a body; unparsable ones
  /// pass through unchanged.
  pub fn for_response(schema: Value) -> Result<Self, ValidationError<'static>> {
    Self::new(schema, ValidateTarget::Response)
  }

  fn new(schema: Value, target: ValidateTarget) -> Result<Self, ValidationError<'static>> {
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
    .filter(|value| value.to_str().is_ok())
    .is_some_and(|value| {
      let mut names = value.as_bytes().windows(4);
      names.any(|name| name.eq_ignore_ascii_case(b"json"))
    })
}

/// Violations one answer lists.
const MAX_LISTED: usize = 32;
/// The validator collects every violation to list them, at many times the size of a body that is
/// wrong throughout; past this size it stops at the first.
const MAX_LISTED_BODY: usize = 64 * 1024;
/// A longer message leaves out the value it is about.
const MAX_MESSAGE: usize = 1024;

/// What is wrong with `value`, which a body of `len` bytes held.
fn violations(validator: &Validator, value: &Value, len: usize) -> Vec<String> {
  if validator.is_valid(value) {
    Vec::new()
  } else if len > MAX_LISTED_BODY {
    let first = validator.validate(value).err();
    first.iter().map(message).collect()
  } else {
    let errors = validator.iter_errors(value).take(MAX_LISTED);
    errors.map(|error| message(&error)).collect()
  }
}

fn message(error: &ValidationError<'_>) -> String {
  let mut text = error.to_string();
  if text.len() > MAX_MESSAGE {
    text = error.masked().to_string();
    text.truncate(text.floor_char_boundary(MAX_MESSAGE));
  }
  text
}

fn refusal(errors: Vec<String>) -> Response {
  let problem = Problem::from_status(StatusCode::BAD_REQUEST);
  problem.with_extension("errors", errors).into_response()
}

impl<M: Mode> Middleware<M> for JsonSchema {
  async fn call(&self, mut req: Request, next: Next<M>) -> Response {
    match self.target {
      ValidateTarget::Request => {
        if !is_json(req.headers().get(CONTENT_TYPE)) {
          return next.run(req).await;
        }
        let collected = match buffer_body(&mut req, Some(self.max_bytes)).await {
          Ok(body) => body,
          Err(error) => return error.into_response(),
        };
        match serde_json::from_slice::<Value>(&collected) {
          Ok(value) => {
            let errors = violations(&self.validator, &value, collected.len());
            if !errors.is_empty() {
              return refusal(errors);
            }
            drop(collected);
            next.run(req).await
          }
          Err(error) => refusal(vec![error.to_string()]),
        }
      }
      ValidateTarget::Response => {
        let resp = next.run(req).await;
        if !is_json(resp.headers().get(CONTENT_TYPE)) {
          return resp;
        }
        let (parts, body) = resp.into_parts();
        let limited = http_body_util::Limited::new(body, self.max_bytes);
        let Ok(collected) = limited.collect().await else {
          // Partially consumed, so the original body cannot be replayed.
          return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let trailers = collected.trailers().cloned();
        let bytes = collected.to_bytes();
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes)
          && let Err(error) = self.validator.validate(&value)
        {
          // Without the value itself, which may be a secret.
          tracing::error!(
            at = %error.instance_path(),
            error = %error.masked(),
            "a response breaks its JSON schema"
          );
          return StatusCode::INTERNAL_SERVER_ERROR.into_response();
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
