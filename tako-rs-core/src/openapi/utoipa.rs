//! `utoipa` integration: derive the spec with `#[derive(OpenApi)]` and serve it with
//! [`OpenApiJson`].

use http::Method;
use http::StatusCode;
pub use tako_rs_macros::utoipa_routes as routes;
pub use utoipa::Modify;
pub use utoipa::OpenApi;
pub use utoipa::ToResponse;
pub use utoipa::ToSchema;
pub use utoipa::openapi;
use utoipa::openapi::path::HttpMethod;

use crate::body::TakoBody;
use crate::handler::Handler;
use crate::responder::Responder;
use crate::router::Router;
use crate::types::Response;

/// Registers one handler of [`routes!`] and records its operation and schemas in `api`.
#[doc(hidden)]
pub fn __route<P, H, T>(router: &mut Router, api: &mut openapi::OpenApi, handler: H)
where
  P: utoipa::Path + utoipa::__dev::SchemaReferences + for<'t> utoipa::__dev::Tags<'t>,
  H: Handler<T> + Clone + 'static,
{
  let path = P::path();
  let methods = P::methods();
  for method in &methods {
    router.route(http_method(method), &path, handler.clone());
  }

  let mut operation = P::operation();
  let tags = P::tags();
  if !tags.is_empty() {
    let operation_tags = operation.tags.get_or_insert_with(Vec::new);
    operation_tags.extend(tags.into_iter().map(str::to_owned));
  }
  api.paths.add_path_operation(&path, methods, operation);

  let mut schemas = Vec::new();
  P::schemas(&mut schemas);
  if !schemas.is_empty() {
    let components = api.components.get_or_insert_with(Default::default);
    components.schemas.extend(schemas);
  }
}

fn http_method(method: &HttpMethod) -> Method {
  match method {
    HttpMethod::Get => Method::GET,
    HttpMethod::Post => Method::POST,
    HttpMethod::Put => Method::PUT,
    HttpMethod::Delete => Method::DELETE,
    HttpMethod::Options => Method::OPTIONS,
    HttpMethod::Head => Method::HEAD,
    HttpMethod::Patch => Method::PATCH,
    HttpMethod::Trace => Method::TRACE,
  }
}

/// Serves the spec as JSON.
///
/// # Examples
///
/// ```rust,ignore
/// use tako::openapi::utoipa::{OpenApi, OpenApiJson};
///
/// #[derive(OpenApi)]
/// #[openapi(paths(health), components(schemas(HealthResponse)))]
/// struct ApiDoc;
///
/// async fn openapi_handler(_req: tako::types::Request) -> OpenApiJson {
///     OpenApiJson(ApiDoc::openapi())
/// }
/// ```
pub struct OpenApiJson(pub openapi::OpenApi);

impl Responder for OpenApiJson {
  fn into_response(self) -> Response {
    match serde_json::to_vec(&self.0) {
      Ok(buf) => {
        let mut res = Response::new(TakoBody::from(buf));
        res.headers_mut().insert(
          http::header::CONTENT_TYPE,
          http::HeaderValue::from_static("application/json"),
        );
        res
      }
      Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
  }
}

/// Serves the spec as YAML; needs the `utoipa-yaml` feature.
#[cfg(feature = "utoipa-yaml")]
pub struct OpenApiYaml(pub openapi::OpenApi);

#[cfg(feature = "utoipa-yaml")]
impl Responder for OpenApiYaml {
  fn into_response(self) -> Response {
    match self.0.to_yaml() {
      Ok(yaml) => {
        let mut res = Response::new(TakoBody::from(yaml));
        res.headers_mut().insert(
          http::header::CONTENT_TYPE,
          http::HeaderValue::from_static("application/x-yaml"),
        );
        res
      }
      Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
  }
}
